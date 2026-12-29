use crate::rpc_server_settings::RpcServerConfig;
use axum::http::header::{
    ACCESS_CONTROL_ALLOW_CREDENTIALS, ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS,
    ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue, VARY,
};
use axum::response::Response as HttpResponse;
use neo_cryptography::Base64;
use neo_cryptography::ct_hash_slice_eq;

#[derive(Clone)]
pub(crate) struct BasicAuth {
    pub(super) user: Vec<u8>,
    pub(super) pass: Vec<u8>,
}

impl std::fmt::Debug for BasicAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BasicAuth")
            .field("user", &"[REDACTED]")
            .field("pass", &"[REDACTED]")
            .finish()
    }
}

impl Drop for BasicAuth {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.user.zeroize();
        self.pass.zeroize();
    }
}

impl BasicAuth {
    pub(crate) fn from_settings(settings: &RpcServerConfig) -> Option<Self> {
        if settings.rpc_user.trim().is_empty() {
            return None;
        }

        Some(Self {
            user: settings.rpc_user.as_bytes().to_vec(),
            pass: settings.rpc_pass.as_bytes().to_vec(),
        })
    }

    /// Whether these credentials may unlock protected RPC methods.
    ///
    /// Global authentication accepts a non-blank username with an empty
    /// password, but that is not a secret: protected methods additionally
    /// require a non-empty password.
    pub(super) fn unlocks_protected_methods(&self) -> bool {
        !self.user.trim_ascii().is_empty() && !self.pass.is_empty()
    }
}

#[derive(Clone)]
pub(super) struct CorsConfig {
    allow_any: bool,
    origins: Vec<HeaderValue>,
}

impl CorsConfig {
    pub(super) fn from_settings(settings: &RpcServerConfig, has_auth: bool) -> Option<Self> {
        let (config, invalid_origins) = Self::parse(settings)?;

        if invalid_origins > 0 {
            tracing::warn!(
                invalid_origins,
                "Ignoring invalid CORS origin entries in allow_origins"
            );
        }
        if !config.allow_any && config.origins.is_empty() {
            tracing::warn!(
                "CORS is enabled but allow_origins contains no valid entries; CORS will be \
                 effectively disabled"
            );
        }

        if config.allow_any && has_auth {
            tracing::warn!(
                "SECURITY WARNING: CORS is configured to allow all origins ('*') while \
                authentication is enabled. This combination is insecure and may expose \
                your RPC server to CSRF attacks. Consider specifying explicit allowed \
                origins in the 'allow_origins' configuration."
            );
        }

        Some(config)
    }

    /// The same configuration as [`Self::from_settings`], without repeating
    /// its startup warnings.
    pub(super) fn from_settings_quiet(settings: &RpcServerConfig) -> Option<Self> {
        Self::parse(settings).map(|(config, _)| config)
    }

    fn parse(settings: &RpcServerConfig) -> Option<(Self, usize)> {
        if !settings.enable_cors {
            return None;
        }

        let allow_any = settings.allow_origins.is_empty();
        let mut invalid_origins = 0usize;
        let origins = settings
            .allow_origins
            .iter()
            .filter_map(|origin| {
                if let Ok(value) = HeaderValue::from_str(origin) {
                    Some(value)
                } else {
                    invalid_origins += 1;
                    None
                }
            })
            .collect::<Vec<_>>();

        Some((Self { allow_any, origins }, invalid_origins))
    }

    pub(super) fn origin_header(
        &self,
        request_origin: Option<&HeaderValue>,
    ) -> Option<HeaderValue> {
        if self.allow_any {
            Some(HeaderValue::from_static("*"))
        } else if let Some(origin) = request_origin {
            self.origins
                .iter()
                .find(|allowed| *allowed == origin)
                .cloned()
        } else {
            None
        }
    }
}

pub(super) fn apply_cors(
    response: &mut HttpResponse,
    cors: Option<&CorsConfig>,
    request_origin: Option<&HeaderValue>,
) {
    if let Some(cors) = cors {
        if let Some(origin) = cors.origin_header(request_origin) {
            response
                .headers_mut()
                .insert(ACCESS_CONTROL_ALLOW_ORIGIN, origin);
        }
        if !cors.allow_any {
            response
                .headers_mut()
                .insert(VARY, HeaderValue::from_static("origin"));
            response.headers_mut().insert(
                ACCESS_CONTROL_ALLOW_CREDENTIALS,
                HeaderValue::from_static("true"),
            );
        }
        response.headers_mut().insert(
            ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("POST, GET, OPTIONS"),
        );
        response.headers_mut().insert(
            ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static("content-type, authorization"),
        );
    }
}

pub(super) fn verify_basic_auth(header: Option<&str>, auth: &BasicAuth) -> bool {
    let header = match header {
        Some(value) => value.trim(),
        None => return false,
    };

    let mut parts = header.splitn(2, ' ');
    let scheme = parts.next().unwrap_or("");
    if !scheme.eq_ignore_ascii_case("basic") {
        return false;
    }

    let value = parts.next().unwrap_or("").trim();

    let Ok(decoded) = Base64::try_decode(value) else {
        return false;
    };

    let Some(index) = decoded.iter().position(|byte| *byte == b':') else {
        return false;
    };

    let (user, pass) = decoded.split_at(index);
    let pass = &pass[1..];

    // Evaluate both digests unconditionally to avoid a username timing oracle.
    let user_ok = ct_hash_slice_eq(user, &auth.user);
    let pass_ok = ct_hash_slice_eq(pass, &auth.pass);
    user_ok & pass_ok
}
