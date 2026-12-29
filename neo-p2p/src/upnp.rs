// Copyright (C) 2015-2025 The Neo Project.
//
// upnp.rs file belongs to the neo project and is free
// software distributed under the MIT software license, see the
// accompanying file LICENSE in the main directory of the
// repository or http://www.opensource.org/licenses/mit-license.php
// for more details.
//
// Redistribution and use in source and binary forms with or without
// modifications are permitted.

use parking_lot::Mutex;
use quick_xml::Reader;
use quick_xml::events::Event;
use reqwest::blocking::{Client, Response};
use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderValue};
use std::io::Read as _;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// Most bytes read from one UPnP reply. A device description and a SOAP answer
/// are a few KiB; whatever answers with more is not a gateway, and the reply
/// is what the XML parser runs on.
const MAX_RESPONSE_BYTES: u64 = 64 * 1024;

fn decode_xml_ref(reference: &str) -> Option<char> {
    match reference {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        num if num.starts_with("#x") || num.starts_with("#X") => u32::from_str_radix(&num[2..], 16)
            .ok()
            .and_then(char::from_u32),
        num if num.starts_with('#') => num[1..].parse::<u32>().ok().and_then(char::from_u32),
        _ => None,
    }
}

/// Escapes XML text characters before interpolating values into SOAP envelopes.
fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Reads a reply body as text, refusing one longer than [`MAX_RESPONSE_BYTES`].
fn read_body(body: impl std::io::Read) -> Result<String, String> {
    let mut text = String::new();
    body.take(MAX_RESPONSE_BYTES + 1)
        .read_to_string(&mut text)
        .map_err(|error| format!("UPnP reply is not UTF-8 text: {error}"))?;
    if text.len() as u64 > MAX_RESPONSE_BYTES {
        return Err("UPnP reply exceeds the size cap".to_string());
    }
    Ok(text)
}

/// Provides methods for interacting with UPnP devices.
///
/// **Important:** All public methods in this type use blocking I/O (synchronous
/// UDP sockets and `reqwest::blocking`). They must not be called directly from
/// an async context on the Tokio runtime; use `tokio::task::spawn_blocking` if
/// needed.
#[derive(Debug)]
pub struct UPnP;

const DEFAULT_WAN_SERVICE_TYPE: &str = "urn:schemas-upnp-org:service:WANIPConnection:1";

#[derive(Clone)]
struct ServiceState {
    service_url: Option<String>,
    service_type: String,
    timeout: Duration,
}

impl ServiceState {
    fn new() -> Self {
        Self {
            service_url: None,
            service_type: DEFAULT_WAN_SERVICE_TYPE.to_string(),
            timeout: Duration::from_secs(3),
        }
    }
}

fn service_state() -> &'static Mutex<ServiceState> {
    static STATE: OnceLock<Mutex<ServiceState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(ServiceState::new()))
}

impl UPnP {
    /// Gets the timeout for discovering the UPnP device.
    pub fn get_timeout() -> Duration {
        service_state().lock().timeout
    }

    /// Sets the timeout for discovering the UPnP device.
    pub fn set_timeout(timeout: Duration) {
        service_state().lock().timeout = timeout;
    }

    /// Sends an Udp broadcast message to discover the UPnP device.
    /// Returns true if the UPnP device is successfully discovered; otherwise, false.
    ///
    /// # Blocking
    ///
    /// This function performs synchronous UDP I/O and must **not** be called
    /// directly from an async context on the Tokio runtime. Wrap it with
    /// `tokio::task::spawn_blocking` at the call site:
    ///
    /// ```ignore
    /// let discovered = tokio::task::spawn_blocking(UPnP::discover).await?;
    /// ```
    pub fn discover() -> bool {
        let Ok(socket) = UdpSocket::bind("0.0.0.0:0") else {
            return false;
        };

        let timeout = Self::get_timeout();
        let _ = socket.set_read_timeout(Some(timeout));
        let _ = socket.set_broadcast(true);

        let req = "M-SEARCH * HTTP/1.1\r\n\
                   HOST: 239.255.255.250:1900\r\n\
                   ST:upnp:rootdevice\r\n\
                   MAN:\"ssdp:discover\"\r\n\
                   MX:3\r\n\r\n";

        let data = req.as_bytes();
        let broadcast_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(239, 255, 255, 250)), 1900);

        // Send three discovery messages
        for _ in 0..3 {
            if socket.send_to(data, broadcast_addr).is_err() {
                return false;
            }
        }

        let mut buffer = [0u8; 0x1000];
        let start = Instant::now();
        let mut recv_errors = 0u32;

        loop {
            if start.elapsed() >= timeout {
                break;
            }

            match socket.recv_from(&mut buffer) {
                Ok((length, src_addr)) => {
                    recv_errors = 0;
                    let src_ip = src_addr.ip();
                    if !Self::is_safe_lan_ip(src_ip) {
                        continue;
                    }
                    if let Ok(resp) = std::str::from_utf8(&buffer[..length]) {
                        let resp_lower = resp.to_ascii_lowercase();
                        if resp_lower.contains("upnp:rootdevice")
                            && let Some(location_pos) = resp_lower.find("location:")
                        {
                            let location_start = location_pos + 9;
                            if let Some(resp_after_location) = resp.get(location_start..)
                                && let Some(cr_pos) = resp_after_location.find('\r')
                            {
                                let location_url = resp_after_location[..cr_pos].trim();
                                if !Self::is_safe_upnp_location_for_sender(
                                    location_url,
                                    Some(src_ip),
                                ) {
                                    continue;
                                }
                                if let Some((service_url, service_type)) =
                                    Self::get_service_endpoint(location_url)
                                    && !service_url.is_empty()
                                {
                                    let mut state = service_state().lock();
                                    state.service_url = Some(service_url);
                                    state.service_type = service_type;
                                    return true;
                                }
                            }
                        }
                    }
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    ) =>
                {
                    break;
                }
                Err(_) => {
                    recv_errors += 1;
                    if recv_errors >= 8 {
                        break;
                    }
                }
            }
        }

        false
    }

    fn get_service_endpoint(location_url: &str) -> Option<(String, String)> {
        // A19/SSRF: only follow LOCATION URLs that resolve to private/loopback hosts.
        if !Self::is_safe_upnp_location(location_url) {
            return None;
        }

        // Never follow redirects: a LAN LOCATION could 302 to IMDS / other link-local.
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(5))
            .build()
            .ok()?;
        let resp = client.get(location_url).send().ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let description = read_body(resp).ok()?;
        let (control, service_type) = Self::control_endpoint_from_description(&description)?;
        let combined = Self::combine_urls(location_url, &control);
        // Absolute control URLs in the device XML must pass the same host gate.
        if !Self::is_safe_upnp_location(&combined) {
            return None;
        }
        Some((combined, service_type))
    }

    #[cfg(test)]
    fn control_url_from_description(description: &str) -> Option<String> {
        Self::control_endpoint_from_description(description).map(|(url, _)| url)
    }

    /// Pulls the `controlURL` and `serviceType` of the first WAN connection service
    /// out of a UPnP device description.
    ///
    /// Returns `None` unless the document names an internet gateway device and a
    /// `WANIPConnection` / `WANPPPConnection` service with a control URL, and when
    /// the XML is malformed at any point before both were seen.
    fn control_endpoint_from_description(description: &str) -> Option<(String, String)> {
        let mut reader = Reader::from_str(description);
        reader.config_mut().trim_text(true);

        let mut buf = Vec::new();
        let mut device_type_ok = false;
        let mut control_url: Option<String> = None;
        let mut service_type: Option<String> = None;
        let mut active_service_type: Option<String> = None;
        let mut in_service = false;
        let mut in_device_type = false;
        let mut in_service_type = false;
        let mut in_control_url = false;
        let mut elem_text = String::new();
        let mut elem_bad_ref = false;

        while let Ok(ev) = reader.read_event_into(&mut buf) {
            match ev {
                Event::Eof => break,
                Event::Text(t) => {
                    if in_device_type || in_service_type || in_control_url {
                        elem_text.push_str(&t);
                    }
                }
                Event::GeneralRef(r) => {
                    if in_device_type || in_service_type || in_control_url {
                        match decode_xml_ref(r.as_ref()) {
                            Some(ch) => elem_text.push(ch),
                            None => elem_bad_ref = true,
                        }
                    }
                }
                Event::Start(e) => {
                    let name = e.name();
                    let name: &str = name.as_ref();
                    let name = name.to_lowercase();
                    if name.ends_with("devicetype") {
                        in_device_type = true;
                        elem_text.clear();
                        elem_bad_ref = false;
                    } else if name.ends_with("service") {
                        in_service = false;
                        active_service_type = None;
                    } else if name.ends_with("servicetype") {
                        in_service_type = true;
                        elem_text.clear();
                        elem_bad_ref = false;
                    } else if name.ends_with("controlurl") {
                        in_control_url = true;
                        elem_text.clear();
                        elem_bad_ref = false;
                    }
                }
                Event::End(e) => {
                    let name = e.name().as_ref().to_ascii_lowercase();
                    if name.ends_with("devicetype") {
                        if in_device_type
                            && !elem_bad_ref
                            && elem_text.trim().contains("InternetGatewayDevice")
                        {
                            device_type_ok = true;
                        }
                        in_device_type = false;
                        elem_text.clear();
                        elem_bad_ref = false;
                    } else if name.ends_with("servicetype") {
                        if in_service_type {
                            let text = elem_text.trim();
                            if !elem_bad_ref
                                && (text.contains("WANIPConnection")
                                    || text.contains("WANPPPConnection"))
                            {
                                in_service = true;
                                active_service_type = Some(text.to_string());
                            } else {
                                in_service = false;
                                active_service_type = None;
                            }
                        }
                        in_service_type = false;
                        elem_text.clear();
                        elem_bad_ref = false;
                    } else if name.ends_with("controlurl") {
                        if in_control_url && in_service && !elem_bad_ref {
                            let text = elem_text.trim();
                            if !text.is_empty() {
                                control_url = Some(text.to_string());
                                service_type = active_service_type.clone();
                            }
                        }
                        in_control_url = false;
                        elem_text.clear();
                        elem_bad_ref = false;
                    } else if name.ends_with("service") {
                        in_service = false;
                        active_service_type = None;
                    }
                }
                _ => {}
            }
            buf.clear();
        }

        if device_type_ok {
            control_url.zip(service_type)
        } else {
            None
        }
    }

    /// Joins a control URL onto the description location. The location's scheme, host and
    /// port always win: an absolute control URL could otherwise name another host.
    fn combine_urls(location: &str, control: &str) -> String {
        let path = match control.find("://") {
            Some(pos) => control[pos + 3..]
                .find('/')
                .map_or("/", |slash| &control[pos + 3 + slash..]),
            None => control,
        };
        let path = path.trim_start_matches('/');
        match location.find("://") {
            Some(pos) => match location[pos + 3..].find('/') {
                Some(slash) => format!("{}/{path}", &location[..pos + 3 + slash]),
                None => format!("{location}/{path}"),
            },
            None => format!("{}/{path}", location.trim_end_matches('/')),
        }
    }

    fn run_command(
        service_url: &str,
        service_type: &str,
        command: &str,
        args: &str,
    ) -> Result<String, String> {
        if !Self::is_safe_upnp_location(service_url) {
            return Err("UPnP service URL failed SSRF host gate".to_string());
        }
        let service_type = xml_escape(service_type);

        let envelope = format!(
            "<?xml version=\"1.0\"?>\
            <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\
            <s:Body>\
            <u:{command} xmlns:u=\"{service_type}\">{args}</u:{command}>\
            </s:Body>\
            </s:Envelope>"
        );

        let mut headers = HeaderMap::new();
        headers.insert(
            "SOAPACTION",
            HeaderValue::from_str(&format!("\"{service_type}#{command}\""))
                .map_err(|e| e.to_string())?,
        );
        headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("text/xml; charset=\"utf-8\""),
        );

        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Self::get_timeout())
            .default_headers(headers)
            .build()
            .map_err(|e| e.to_string())?;

        let resp: Response = client
            .post(service_url)
            .body(envelope)
            .send()
            .map_err(|e| e.to_string())?;

        let status = resp.status();
        let text = read_body(resp)?;
        if !status.is_success() {
            // The device's own fault text, cut to a size a log line survives.
            let detail: String = text.chars().take(256).collect();
            return Err(format!("UPnP SOAP error: HTTP {status}: {detail}"));
        }
        Ok(text)
    }

    /// Forwards a port on the UPnP device.
    /// Mirrors C# `UPnP.ForwardPort(int port, ProtocolType protocol, string description)`.
    /// Returns true if the port is successfully forwarded; otherwise, false.
    ///
    /// # Blocking
    ///
    /// This function performs synchronous HTTP I/O via `reqwest::blocking` and
    /// must **not** be called directly from an async context on the Tokio
    /// runtime. Wrap it with `tokio::task::spawn_blocking` at the call site.
    pub fn forward_port(port: i32, protocol: &str, description: &str) -> bool {
        let (Some(service_url), service_type) = ({
            let st = service_state().lock();
            (st.service_url.clone(), st.service_type.clone())
        }) else {
            return false;
        };

        let Some(internal_ip) = Self::get_local_ip() else {
            return false;
        };

        let protocol = xml_escape(protocol);
        let description = xml_escape(description);
        let args = format!(
            "<NewRemoteHost></NewRemoteHost>\
            <NewExternalPort>{port}</NewExternalPort>\
            <NewProtocol>{protocol}</NewProtocol>\
            <NewInternalPort>{port}</NewInternalPort>\
            <NewInternalClient>{internal_ip}</NewInternalClient>\
            <NewEnabled>1</NewEnabled>\
            <NewPortMappingDescription>{description}</NewPortMappingDescription>\
            <NewLeaseDuration>0</NewLeaseDuration>"
        );

        Self::run_command(&service_url, &service_type, "AddPortMapping", &args).is_ok()
    }

    /// Deletes a forwarded port on the UPnP device.
    /// Mirrors C# `UPnP.DeleteForwardingRule(int port, ProtocolType protocol)`.
    /// Returns true if the port forwarding is successfully deleted; otherwise, false.
    ///
    /// # Blocking
    ///
    /// This function performs synchronous HTTP I/O via `reqwest::blocking` and
    /// must **not** be called directly from an async context on the Tokio
    /// runtime. Wrap it with `tokio::task::spawn_blocking` at the call site.
    pub fn delete_forwarding_rule(port: i32, protocol: &str) -> bool {
        let (Some(service_url), service_type) = ({
            let st = service_state().lock();
            (st.service_url.clone(), st.service_type.clone())
        }) else {
            return false;
        };

        let protocol = xml_escape(protocol);
        let args = format!(
            "<NewRemoteHost></NewRemoteHost>\
            <NewExternalPort>{port}</NewExternalPort>\
            <NewProtocol>{protocol}</NewProtocol>"
        );

        Self::run_command(&service_url, &service_type, "DeletePortMapping", &args).is_ok()
    }

    /// Gets the external IP address from the UPnP device.
    ///
    /// # Blocking
    ///
    /// This function performs synchronous HTTP I/O via `reqwest::blocking` and
    /// must **not** be called directly from an async context on the Tokio
    /// runtime. Wrap it with `tokio::task::spawn_blocking` at the call site.
    pub fn get_external_ip() -> Option<String> {
        let (service_url, service_type) = {
            let st = service_state().lock();
            (st.service_url.clone()?, st.service_type.clone())
        };

        match Self::run_command(&service_url, &service_type, "GetExternalIPAddress", "") {
            Ok(response) => {
                let mut reader = Reader::from_str(&response);
                reader.config_mut().trim_text(true);
                let mut buf = Vec::new();
                let mut in_node = false;
                let mut elem_text = String::new();
                let mut elem_bad_ref = false;
                while let Ok(ev) = reader.read_event_into(&mut buf) {
                    match ev {
                        Event::Eof => break,
                        Event::Start(e) => {
                            let name = e.name();
                            if name.as_ref().eq_ignore_ascii_case("NewExternalIPAddress") {
                                in_node = true;
                                elem_text.clear();
                                elem_bad_ref = false;
                            }
                        }
                        Event::Text(t) if in_node => {
                            elem_text.push_str(&t);
                        }
                        Event::GeneralRef(r) if in_node => match decode_xml_ref(r.as_ref()) {
                            Some(ch) => elem_text.push(ch),
                            None => elem_bad_ref = true,
                        },
                        Event::End(e) => {
                            let name = e.name();
                            if name.as_ref().eq_ignore_ascii_case("NewExternalIPAddress") {
                                if !elem_bad_ref {
                                    let ip = elem_text.trim();
                                    if !ip.is_empty() {
                                        return Some(ip.to_string());
                                    }
                                }
                                in_node = false;
                                elem_text.clear();
                                elem_bad_ref = false;
                            }
                        }
                        _ => {}
                    }
                    buf.clear();
                }
                None
            }
            Err(_) => None,
        }
    }

    fn is_safe_lan_ip(ip: IpAddr) -> bool {
        match ip {
            // RFC1918 only in production (loopback allowed solely in unit tests).
            // IPv4 link-local (169.254.0.0/16) includes cloud IMDS and is excluded.
            IpAddr::V4(v4) => v4.is_private() || (cfg!(test) && v4.is_loopback()),
            IpAddr::V6(v6) => {
                // Reject AWS IPv6 IMDS (`fd00:ec2::254`) even though it sits in fc00::/7.
                if v6 == std::net::Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x254) {
                    return false;
                }
                (cfg!(test) && v6.is_loopback())
                    || v6.is_unique_local()
                    || v6.is_unicast_link_local()
            }
        }
    }

    fn is_safe_upnp_location_for_sender(location_url: &str, sender: Option<IpAddr>) -> bool {
        let Ok(url) = url::Url::parse(location_url) else {
            return false;
        };
        if url.scheme() != "http" && url.scheme() != "https" {
            return false;
        }
        // Prefer Url's typed host: host_str() for IPv6 is not always IpAddr-parseable.
        let host_ip = match url.host() {
            Some(url::Host::Ipv4(v4)) => IpAddr::V4(v4),
            Some(url::Host::Ipv6(v6)) => IpAddr::V6(v6),
            // Hostnames are rejected: SSDP LOCATION must be an IP on the LAN.
            Some(url::Host::Domain(_)) | None => return false,
        };
        if !Self::is_safe_lan_ip(host_ip) {
            return false;
        }
        match sender {
            Some(src_ip) => Self::is_safe_lan_ip(src_ip) && host_ip == src_ip,
            None => true,
        }
    }

    fn is_safe_upnp_location(location_url: &str) -> bool {
        Self::is_safe_upnp_location_for_sender(location_url, None)
    }

    fn get_local_ip() -> Option<String> {
        // Determine the primary local IPv4 by opening a UDP socket
        use std::net::UdpSocket;

        let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
        socket.connect("8.8.8.8:80").ok()?;
        let addr = socket.local_addr().ok()?;
        Some(addr.ip().to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replies_over_the_size_cap_or_not_text_are_refused() {
        let small = "<root>gateway</root>".repeat(100);
        assert_eq!(read_body(small.as_bytes()).expect("within the cap"), small);

        let oversized = " ".repeat(MAX_RESPONSE_BYTES as usize + 1);
        assert!(read_body(oversized.as_bytes()).is_err(), "over the cap");

        let exactly_cap = " ".repeat(MAX_RESPONSE_BYTES as usize);
        assert!(read_body(exactly_cap.as_bytes()).is_ok(), "at the cap");

        // The reader stops at the cap rather than draining the rest.
        let mut endless = std::io::repeat(b' ');
        assert!(read_body(&mut endless).is_err());

        assert!(
            read_body([0xff, 0xfe, 0xfd].as_slice()).is_err(),
            "not UTF-8"
        );
    }

    #[test]
    fn rejects_public_hostname_and_ipv4_link_local_upnp_locations() {
        assert!(!UPnP::is_safe_upnp_location(
            "http://8.8.8.8:1900/rootDesc.xml"
        ));
        assert!(!UPnP::is_safe_upnp_location(
            "http://router.local/rootDesc.xml"
        ));
        assert!(!UPnP::is_safe_upnp_location("file:///etc/passwd"));
        // Cloud metadata / APIPA must not pass the LAN allowlist.
        assert!(!UPnP::is_safe_upnp_location(
            "http://169.254.169.254/latest/meta-data/"
        ));
        assert!(!UPnP::is_safe_upnp_location(
            "http://169.254.1.1:1900/rootDesc.xml"
        ));
    }

    #[test]
    fn control_url_comes_from_a_gateway_wan_service_only() {
        let description = "<?xml version=\"1.0\"?>
            <root xmlns=\"urn:schemas-upnp-org:device-1-0\">
              <device>
                <deviceType>urn:schemas-upnp-org:device:InternetGatewayDevice:1</deviceType>
                <deviceList>
                  <device>
                    <deviceType>urn:schemas-upnp-org:device:WANDevice:1</deviceType>
                    <serviceList>
                      <service>
                        <serviceType>urn:schemas-upnp-org:service:WANCommonInterfaceConfig:1</serviceType>
                        <controlURL>/ctl/Common</controlURL>
                      </service>
                      <service>
                        <serviceType>urn:schemas-upnp-org:service:WANIPConnection:1</serviceType>
                        <controlURL>/ctl/IPConn</controlURL>
                      </service>
                    </serviceList>
                  </device>
                </deviceList>
              </device>
            </root>";
        assert_eq!(
            UPnP::control_url_from_description(description).as_deref(),
            Some("/ctl/IPConn"),
            "the WAN connection service's control URL, not the first service's"
        );

        // A control URL outside any service, or the device type, is not enough.
        let no_service = "<root><controlURL>/ctl/IPConn</controlURL></root>";
        assert_eq!(UPnP::control_url_from_description(no_service), None);
        let no_gateway = description.replace("InternetGatewayDevice", "OtherDevice");
        assert_eq!(UPnP::control_url_from_description(&no_gateway), None);
        let truncated = &description[..description.len() / 2];
        assert_eq!(UPnP::control_url_from_description(truncated), None);
    }

    #[test]
    fn malformed_descriptions_are_refused_without_hanging() {
        let hostile = [
            "<service>".repeat(10_000),
            "<&>".repeat(10_000),
            "&bomb;".repeat(10_000),
            "<!DOCTYPE d [<!ENTITY e SYSTEM \"file:///etc/passwd\">]>".to_string(),
            "a \"b=\"".repeat(10_000),
        ];
        for description in &hostile {
            assert_eq!(UPnP::control_url_from_description(description), None);
        }
    }

    #[test]
    fn control_urls_are_joined_onto_the_location() {
        // An absolute control URL still addresses the location's own host.
        assert_eq!(
            UPnP::combine_urls("http://192.168.1.1:1900/rootDesc.xml", "http://8.8.8.8/ctl"),
            "http://192.168.1.1:1900/ctl"
        );
        assert_eq!(
            UPnP::combine_urls("http://192.168.1.1:1900/rootDesc.xml", "8.8.8.8/ctl"),
            "http://192.168.1.1:1900/8.8.8.8/ctl"
        );
        assert_eq!(
            UPnP::combine_urls("http://[fe80::1]:1900/rootDesc.xml", "/ctl?x=1"),
            "http://[fe80::1]:1900/ctl?x=1"
        );
        assert_eq!(
            UPnP::combine_urls("http://192.168.1.1:1900/rootDesc.xml", "/ctl/IPConn"),
            "http://192.168.1.1:1900/ctl/IPConn"
        );
        assert_eq!(
            UPnP::combine_urls("http://192.168.1.1:1900", "/ctl/IPConn"),
            "http://192.168.1.1:1900/ctl/IPConn"
        );
    }

    #[test]
    fn accepts_private_v4_and_link_local_v6_upnp_locations() {
        assert!(UPnP::is_safe_upnp_location(
            "http://192.168.1.1:1900/rootDesc.xml"
        ));
        assert!(UPnP::is_safe_upnp_location(
            "http://10.0.0.2:2869/rootDesc.xml"
        ));
        assert!(UPnP::is_safe_upnp_location(
            "http://127.0.0.1:1900/rootDesc.xml"
        ));
        assert!(UPnP::is_safe_upnp_location(
            "http://[fe80::1]:1900/rootDesc.xml"
        ));
        assert!(UPnP::is_safe_upnp_location(
            "http://[fd12:3456:789a::1]:1900/rootDesc.xml"
        ));
        assert!(!UPnP::is_safe_upnp_location(
            "http://[fd00:ec2::254]/latest/meta-data/"
        ));
        // SSDP response sender IP must match the LOCATION host IP.
        assert!(UPnP::is_safe_upnp_location_for_sender(
            "http://192.168.1.1:1900/rootDesc.xml",
            Some(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1))),
        ));
        assert!(!UPnP::is_safe_upnp_location_for_sender(
            "http://192.168.1.1:1900/rootDesc.xml",
            Some(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 2))),
        ));
        assert!(!UPnP::is_safe_upnp_location_for_sender(
            "http://192.168.1.1:1900/rootDesc.xml",
            Some(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))),
        ));
    }

    #[test]
    fn xml_escape_and_case_insensitive_service_end_tag_work() {
        assert_eq!(
            xml_escape("TCP</NewProtocol>&\"'"),
            "TCP&lt;/NewProtocol&gt;&amp;&quot;&apos;"
        );
        let mixed_case = "<root>\
            <deviceType>urn:schemas-upnp-org:device:InternetGatewayDevice:1</deviceType>\
            <SERVICE><serviceType>urn:schemas-upnp-org:service:WANIPConnection:1</serviceType></SERVICE>\
            <controlURL>/ctl/Outside</controlURL>\
            </root>";
        assert_eq!(UPnP::control_url_from_description(mixed_case), None);
    }

    #[test]
    fn control_url_decodes_xml_general_refs() {
        let description = "<root>\
            <deviceType>urn:schemas-upnp-org:device:InternetGatewayDevice:1</deviceType>\
            <service>\
              <serviceType>urn:schemas-upnp-org:service:WANIPConnection:1</serviceType>\
              <controlURL>/ctl/IPConn?a=1&amp;b=2</controlURL>\
            </service>\
            </root>";
        assert_eq!(
            UPnP::control_url_from_description(description).as_deref(),
            Some("/ctl/IPConn?a=1&b=2")
        );
    }
}
