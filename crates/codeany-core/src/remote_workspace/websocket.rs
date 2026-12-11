//! Run socket monitors as supervised AGL jobs, sharing command deadlines, output
//! cursors and cancellation. Pass the source via stdin to keep URLs out of argv.
use std::{collections::HashSet, io::Write, net::IpAddr};

use anyhow::{Context, Result, ensure};
use futures::StreamExt;
use ip_network::IpNetwork;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::net::{TcpStream, lookup_host};
use tokio_tungstenite::{
    client_async_tls_with_config,
    tungstenite::{ClientRequestBuilder, Message, protocol::WebSocketConfig},
};
use url::{Host, Url};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Source {
    url: String,
    #[serde(default)]
    protocols: Vec<String>,
}

impl Source {
    fn validate(&self) -> Result<Url> {
        ensure!(
            self.url.is_ascii()
                && !self
                    .url
                    .bytes()
                    .any(|b| b.is_ascii_whitespace() || b.is_ascii_control() || b == b'\\'),
            "expected an ASCII WebSocket URL without whitespace"
        );
        let url = Url::parse(&self.url)?;
        ensure!(
            matches!(url.scheme(), "ws" | "wss")
                && url.has_host()
                && url.username().is_empty()
                && url.password().is_none()
                && url.fragment().is_none(),
            "expected a ws:// or wss:// URL without credentials or fragment"
        );
        let mut seen = HashSet::new();
        for name in &self.protocols {
            ensure!(
                !name.is_empty()
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
                    && seen.insert(name),
                "invalid or duplicate WebSocket subprotocol"
            );
        }
        Ok(url)
    }
}

pub(super) fn helper_params(source: &Value) -> Result<Value> {
    serde_json::from_value::<Source>(source.clone())?.validate()?;
    Ok(
        json!({"argv":[std::env::current_exe()?, "--workspace-websocket-monitor"], "stdin":source.to_string()}),
    )
}

fn public_address(ip: IpAddr) -> bool {
    // Exclude address translation and tunnelling prefixes as well as local,
    // multicast, reserved and link-local destinations.
    if let IpAddr::V6(v6) = ip {
        let [a, b, ..] = v6.segments();
        if !(0x2000..0x4000).contains(&a) || a == 0x2002 || (a == 0x2001 && b < 0x200) {
            return false;
        }
    }
    !ip.is_multicast() && IpNetwork::from(ip).is_global()
}

async fn watch(source: Source) -> Result<()> {
    let url = source.validate()?;
    let port = url
        .port_or_known_default()
        .context("missing WebSocket port")?;
    let host = match url.host().context("missing WebSocket host")? {
        Host::Domain(s) => s.to_owned(),
        Host::Ipv4(ip) => ip.to_string(),
        Host::Ipv6(ip) => ip.to_string(),
    };
    let addresses: Vec<_> = lookup_host((host.as_str(), port)).await?.collect();
    ensure!(
        !addresses.is_empty() && addresses.iter().all(|a| public_address(a.ip())),
        "WebSocket monitor requires a public network address"
    );
    // Connect to the verified addresses directly. The original hostname remains
    // in the handshake and TLS certificate verification.
    let stream = TcpStream::connect(addresses.as_slice()).await?;
    receive(&source, &url, stream, std::io::stdout()).await
}

async fn receive(
    source: &Source,
    url: &Url,
    stream: TcpStream,
    mut output: impl Write,
) -> Result<()> {
    let mut request = ClientRequestBuilder::new(url.as_str().parse()?);
    for protocol in &source.protocols {
        request = request.with_sub_protocol(protocol);
    }
    let limit = Some(1024 * 1024);
    let config = WebSocketConfig::default()
        .max_message_size(limit)
        .max_frame_size(limit);
    let (mut socket, _) = client_async_tls_with_config(request, stream, Some(config), None).await?;
    while let Some(message) = socket.next().await {
        let (event, done) = match message? {
            Message::Text(text) => (json!({"text":text.as_str()}), false),
            Message::Binary(bytes) => (json!({"binary_bytes":bytes.len()}), false),
            Message::Close(frame) => (
                json!({"closed":true, "code":frame.map(|f| u16::from(f.code))}),
                true,
            ),
            Message::Ping(_) => {
                use futures::SinkExt;
                socket.flush().await?;
                continue;
            }
            _ => continue,
        };
        writeln!(output, "{event}")?;
        output.flush()?;
        if done {
            break;
        }
    }
    Ok(())
}

pub fn websocket_helper() -> Result<()> {
    let source = serde_json::from_reader(std::io::stdin().lock())?;
    super::agl_bridge::runtime().block_on(watch(source))
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::SinkExt;

    #[tokio::test]
    async fn socket_events_preserve_message_boundaries_and_close_status() {
        for bad in [
            "127.0.0.1",
            "169.254.169.254",
            "::ffff:127.0.0.1",
            "fd00::1",
            "100.64.0.1",
        ] {
            assert!(!public_address(bad.parse().unwrap()));
        }
        assert!(public_address("8.8.8.8".parse().unwrap()));
        assert!(helper_params(&json!({"url":"wss://host","protocols":["logs","logs"]})).is_err());
        assert!(helper_params(&json!({"url":"wss://user:pass@host"})).is_err());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let source = Source {
            url: format!("ws://{addr}/logs"),
            protocols: vec![],
        };
        let server =
            tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
                socket.send(Message::Text("one\ntwo".into())).await.unwrap();
                socket
                    .send(Message::Binary(vec![0; 3].into()))
                    .await
                    .unwrap();
                socket.close(Some(tokio_tungstenite::tungstenite::protocol::CloseFrame {
                code: tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Normal,
                reason: "done".into(),
            })).await.unwrap();
            });
        let mut output = Vec::new();
        receive(
            &source,
            &source.validate().unwrap(),
            TcpStream::connect(addr).await.unwrap(),
            &mut output,
        )
        .await
        .unwrap();
        server.await.unwrap();
        let events: Vec<Value> = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(
            events,
            vec![
                json!({"text":"one\ntwo"}),
                json!({"binary_bytes":3}),
                json!({"closed":true,"code":1000})
            ]
        );
    }
}
