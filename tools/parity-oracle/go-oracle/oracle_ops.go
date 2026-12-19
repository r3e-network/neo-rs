package main

import (
	"bytes"
	"encoding/hex"
	"mime"
	"net"
	"net/url"
	"slices"
	"strings"
	"unicode/utf8"

	json "github.com/nspcc-dev/go-ordered-json"
	"github.com/nspcc-dev/neo-go/pkg/core/transaction"
	"github.com/nspcc-dev/neo-go/pkg/services/oracle/jsonpath"
)

var neoGoReservedCIDRs []*net.IPNet

func init() {
	cidrs := []string{
		"10.0.0.0/8",
		"100.64.0.0/10",
		"127.0.0.0/8",
		"169.254.0.0/16",
		"172.16.0.0/12",
		"192.0.0.0/24",
		"192.168.0.0/16",
		"198.18.0.0/15",
		"fc00::/7",
		"fe80::/10",
		"fec0::/10",
	}
	for _, c := range cidrs {
		_, n, err := net.ParseCIDR(c)
		if err == nil {
			neoGoReservedCIDRs = append(neoGoReservedCIDRs, n)
		}
	}
}

func isReservedIP(ip net.IP) bool {
	if ip == nil {
		return true
	}
	if !ip.IsGlobalUnicast() {
		return true
	}
	if ip4 := ip.To4(); ip4 != nil {
		ip = ip4
	} else if len(ip) == net.IPv6len && ip[0] == 0x20 && ip[1] == 0x02 {
		// 6to4 (2002::/16) check mirroring neo-go/pkg/services/oracle/network.go
		embedded := net.IP{ip[2], ip[3], ip[4], ip[5]}
		if !embedded.IsGlobalUnicast() {
			return true
		}
		for _, n := range neoGoReservedCIDRs {
			if n.Contains(embedded) {
				return true
			}
		}
	}
	for _, n := range neoGoReservedCIDRs {
		if n.Contains(ip) {
			return true
		}
	}
	return false
}

func handleOracleFilter(req map[string]any) map[string]any {
	input := getString(req, "input", "")
	if !utf8.ValidString(input) {
		return map[string]any{"code": "Error", "result_hex": "", "error": "invalid UTF-8 input"}
	}
	filterVal, hasFilter := req["filter"]
	filterStr, isStr := filterVal.(string)
	var outBytes []byte
	if !hasFilter || !isStr || filterStr == "" {
		outBytes = []byte(input)
	} else {
		dec := json.NewDecoder(bytes.NewReader([]byte(input)))
		dec.UseOrderedObject()
		var doc any
		if err := dec.Decode(&doc); err != nil {
			return map[string]any{"code": "Error", "result_hex": "", "error": err.Error()}
		}
		res, ok := jsonpath.Get(filterStr, doc)
		if !ok {
			return map[string]any{"code": "Error", "result_hex": "", "error": "invalid JSONPath"}
		}
		enc, err := json.Marshal(res)
		if err != nil {
			return map[string]any{"code": "Error", "result_hex": "", "error": err.Error()}
		}
		outBytes = enc
	}
	if len(outBytes) > transaction.MaxOracleResultSize {
		return map[string]any{"code": "ResponseTooLarge", "result_hex": ""}
	}
	return map[string]any{
		"code":       "Success",
		"result_hex": hex.EncodeToString(outBytes),
	}
}

func handleOraclePolicy(req map[string]any) map[string]any {
	kind := getString(req, "kind", "")
	switch kind {
	case "scheme":
		rawURL := getString(req, "url", "")
		u, err := url.ParseRequestURI(rawURL)
		if err != nil {
			return map[string]any{"code": "Error"}
		}
		switch strings.ToLower(u.Scheme) {
		case "https", "neofs":
			return map[string]any{"code": "Supported"}
		default:
			return map[string]any{"code": "ProtocolNotSupported"}
		}
	case "redirect":
		cur := getString(req, "current", "")
		loc := getString(req, "location", "")
		curURL, err := url.Parse(cur)
		if err != nil {
			return map[string]any{"allowed": false, "code": "ProtocolNotSupported", "next": nil}
		}
		locURL, err := url.Parse(loc)
		if err != nil {
			return map[string]any{"allowed": false, "code": "ProtocolNotSupported", "next": nil}
		}
		next := curURL.ResolveReference(locURL)
		if strings.EqualFold(curURL.Scheme, "https") && !strings.EqualFold(next.Scheme, "https") {
			return map[string]any{"allowed": false, "code": "ProtocolNotSupported", "next": nil}
		}
		if !strings.EqualFold(next.Scheme, "https") && !strings.EqualFold(next.Scheme, "neofs") {
			return map[string]any{"allowed": false, "code": "ProtocolNotSupported", "next": nil}
		}
		return map[string]any{"allowed": true, "code": "Allowed", "next": next.String()}
	case "content_type":
		hdr := getString(req, "header", "")
		allowed := []string{"application/json"}
		if rawAllowed, ok := req["allowed"].([]any); ok {
			allowed = make([]string, 0, len(rawAllowed))
			for _, x := range rawAllowed {
				if s, ok := x.(string); ok {
					allowed = append(allowed, strings.TrimSpace(strings.ToLower(s)))
				}
			}
		}
		if len(allowed) == 0 {
			return map[string]any{"code": "Success"}
		}
		typ, _, err := mime.ParseMediaType(hdr)
		if err != nil {
			return map[string]any{"code": "ContentTypeNotSupported"}
		}
		if slices.Contains(allowed, strings.ToLower(typ)) {
			return map[string]any{"code": "Success"}
		}
		return map[string]any{"code": "ContentTypeNotSupported"}
	case "is_internal_ip":
		ipStr := getString(req, "ip", "")
		ip := net.ParseIP(ipStr)
		return map[string]any{"is_internal": isReservedIP(ip)}
	default:
		return map[string]any{"harness_error": "unknown oracle_policy kind: " + kind}
	}
}
