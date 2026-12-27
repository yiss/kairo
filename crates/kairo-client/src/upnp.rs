//! Minimal UPnP IGD (Internet Gateway Device) client for PSN remote play.
//!
//! Discovers an IGD via SSDP, reads the WANIPConnection/WANPPPConnection
//! control URL from its device description and issues SOAP calls to query the
//! external IP address and add/delete UDP port mappings. This is the Rust
//! equivalent of the miniupnpc usage in chiaki-ng's `holepunch.c`.

use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::time::{Duration, Instant};

use kairo_core::{Error, Result};

/// Discovered UPnP gateway.
#[derive(Debug, Clone)]
pub struct UpnpGateway {
    pub local_ip: String,
    pub control_url: String,
    pub service_type: String,
}

fn extract_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}");
    let start = xml.find(&open)?;
    let after = &xml[start + open.len()..];
    let gt = after.find('>')?;
    let rest = &after[gt + 1..];
    let close = format!("</{tag}>");
    let end = rest.find(&close)?;
    Some(rest[..end].trim().to_string())
}

fn find_all_tags(xml: &str, tag: &str) -> Vec<String> {
    let mut out = Vec::new();
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut rest = xml;
    while let Some(start) = rest.find(&open) {
        let after = &rest[start + open.len()..];
        let Some(gt) = after.find('>') else { break };
        let body = &after[gt + 1..];
        let Some(end) = body.find(&close) else { break };
        out.push(body[..end].trim().to_string());
        rest = &body[end + close.len()..];
    }
    out
}

fn http_request(
    method: &str,
    url: &str,
    extra_headers: &[(&str, String)],
    body: Option<&str>,
) -> Result<(u16, String)> {
    let rest = url.strip_prefix("http://").ok_or(Error::InvalidData)?;
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let addr: SocketAddr = authority
        .to_socket_addrs()
        .map_err(|_| Error::Network)?
        .next()
        .ok_or(Error::InvalidData)?;
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    let body_bytes = body.unwrap_or("").as_bytes();
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\nUser-Agent: kairo/1.0 UPnP/1.0\r\n"
    );
    for (k, v) in extra_headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if body.is_some() {
        req.push_str(&format!("Content-Length: {}\r\n", body_bytes.len()));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes())?;
    if !body_bytes.is_empty() {
        stream.write_all(body_bytes)?;
    }
    let mut buf = Vec::new();
    let mut_stream = &mut stream;
    let _ = mut_stream.read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf).into_owned();
    let status = text
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or(Error::InvalidResponse)?;
    let body = text
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_string())
        .unwrap_or_default();
    Ok((status, body))
}

fn parse_gateway_description(location: &str, xml: &str, local_ip: &str) -> Option<UpnpGateway> {
    let base = extract_tag(xml, "URLBase").unwrap_or_else(|| {
        // scheme://authority from location
        if let Some(rest) = location.strip_prefix("http://") {
            let authority = rest.split('/').next().unwrap_or(rest);
            format!("http://{authority}")
        } else {
            String::new()
        }
    });
    for service in find_all_tags(xml, "service") {
        let st = extract_tag(&service, "serviceType")?;
        if !st.contains("WANIPConnection") && !st.contains("WANPPPConnection") {
            continue;
        }
        let control = extract_tag(&service, "controlURL")?;
        let control_url = if control.starts_with("http://") {
            control
        } else if control.starts_with('/') {
            format!("{}{}", base.trim_end_matches('/'), control)
        } else {
            format!("{}/{}", base.trim_end_matches('/'), control)
        };
        return Some(UpnpGateway {
            local_ip: local_ip.to_string(),
            control_url,
            service_type: st,
        });
    }
    None
}

fn local_ip_for_route() -> String {
    UdpSocket::bind("0.0.0.0:0")
        .ok()
        .and_then(|s| {
            s.connect("8.8.8.8:80").ok()?;
            s.local_addr().ok()
        })
        .map(|a| a.ip().to_string())
        .filter(|ip| ip != "0.0.0.0")
        .unwrap_or_else(|| "127.0.0.1".into())
}

/// Discover a UPnP IGD on the local network (SSDP + description fetch).
pub fn discover(timeout: Duration) -> Option<UpnpGateway> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.set_read_timeout(Some(Duration::from_millis(200)))
        .ok()?;
    let msg = "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 2\r\nST: urn:schemas-upnp-org:device:InternetGatewayDevice:1\r\n\r\n";
    sock.send_to(msg.as_bytes(), "239.255.255.250:1900").ok()?;
    let local_ip = local_ip_for_route();
    let deadline = Instant::now() + timeout;
    let mut locations: Vec<String> = Vec::new();
    let mut buf = [0u8; 2048];
    while Instant::now() < deadline && locations.len() < 4 {
        match sock.recv_from(&mut buf) {
            Ok((n, _)) => {
                let text = String::from_utf8_lossy(&buf[..n]);
                for line in text.lines() {
                    if let Some((k, v)) = line.split_once(':') {
                        if k.trim().eq_ignore_ascii_case("LOCATION") {
                            let loc = v.trim().to_string();
                            if !locations.contains(&loc) {
                                locations.push(loc);
                            }
                        }
                    }
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) => {}
            Err(_) => break,
        }
    }
    for loc in locations {
        match http_request("GET", &loc, &[], None) {
            Ok((200, body)) => {
                if let Some(gw) = parse_gateway_description(&loc, &body, &local_ip) {
                    log::info!(target: "kairo::upnp", "UPnP gateway found at {} (local IP {})", gw.control_url, gw.local_ip);
                    return Some(gw);
                }
            }
            Ok((code, _)) => {
                log::debug!(target: "kairo::upnp", "UPnP description {loc} returned HTTP {code}")
            }
            Err(e) => log::debug!(target: "kairo::upnp", "UPnP description {loc} failed: {e}"),
        }
    }
    None
}

fn soap_call(gateway: &UpnpGateway, action: &str, args: &str) -> Result<String> {
    let envelope = format!(
        "<?xml version=\"1.0\"?><s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body><u:{action} xmlns:u=\"{}\">{args}</u:{action}></s:Body></s:Envelope>",
        gateway.service_type
    );
    let soap_action = format!("\"{}#{action}\"", gateway.service_type);
    let headers = [
        ("Content-Type", "text/xml; charset=\"utf-8\"".to_string()),
        ("SOAPAction", soap_action),
    ];
    let (status, body) = http_request("POST", &gateway.control_url, &headers, Some(&envelope))?;
    if status != 200 {
        return Err(Error::HttpNonOk(status));
    }
    Ok(body)
}

impl UpnpGateway {
    /// Query the router's external IPv4 address.
    pub fn external_ip(&self) -> Result<IpAddr> {
        let body = soap_call(self, "GetExternalIPAddress", "")?;
        let ip = extract_tag(&body, "NewExternalIPAddress").ok_or(Error::InvalidResponse)?;
        ip.parse::<IpAddr>().map_err(|_| Error::InvalidResponse)
    }

    /// Add a UDP port mapping (external port == internal port).
    pub fn add_udp_mapping(&self, port: u16, description: &str) -> Result<()> {
        let desc = description
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        let args = format!(
            "<NewRemoteHost></NewRemoteHost><NewExternalPort>{port}</NewExternalPort><NewProtocol>UDP</NewProtocol><NewInternalPort>{port}</NewInternalPort><NewInternalClient>{}</NewInternalClient><NewEnabled>1</NewEnabled><NewPortMappingDescription>{desc}</NewPortMappingDescription><NewLeaseDuration>0</NewLeaseDuration>",
            self.local_ip
        );
        soap_call(self, "AddPortMapping", &args).map(|_| ())
    }

    /// Delete a UDP port mapping.
    pub fn delete_udp_mapping(&self, port: u16) -> Result<()> {
        let args = format!(
            "<NewRemoteHost></NewRemoteHost><NewExternalPort>{port}</NewExternalPort><NewProtocol>UDP</NewProtocol>"
        );
        soap_call(self, "DeletePortMapping", &args).map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DESC: &str = r#"<?xml version="1.0"?>
<root xmlns="urn:schemas-upnp-org:device-1-0">
  <URLBase>http://192.168.1.1:5000/</URLBase>
  <device>
    <deviceType>urn:schemas-upnp-org:device:InternetGatewayDevice:1</deviceType>
    <serviceList>
      <service>
        <serviceType>urn:schemas-upnp-org:service:WANIPConnection:1</serviceType>
        <controlURL>/ctl/IPConn</controlURL>
      </service>
    </serviceList>
  </device>
</root>"#;

    #[test]
    fn parses_gateway_description() {
        let gw =
            parse_gateway_description("http://192.168.1.1:1900/desc.xml", DESC, "192.168.1.50")
                .unwrap();
        assert_eq!(gw.control_url, "http://192.168.1.1:5000/ctl/IPConn");
        assert_eq!(
            gw.service_type,
            "urn:schemas-upnp-org:service:WANIPConnection:1"
        );
        assert_eq!(gw.local_ip, "192.168.1.50");
        let body = "<s:Envelope><s:Body><u:GetExternalIPAddressResponse><NewExternalIPAddress>203.0.113.9</NewExternalIPAddress></u:GetExternalIPAddressResponse></s:Body></s:Envelope>";
        assert_eq!(
            extract_tag(body, "NewExternalIPAddress").unwrap(),
            "203.0.113.9"
        );
    }
}
