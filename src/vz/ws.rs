//! The browser viewer's WebSocket for a macOS VM. QEMU serves one next to its VNC port;
//! Apple's VNC server doesn't, so the helper relays the bytes between the two.

use anyhow::{Context, Result};
use futures::{SinkExt, StreamExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
use tokio_tungstenite::tungstenite::http::HeaderValue;

/// Relay WebSocket clients of `listener` (on 127.0.0.1) to the VNC server on `vnc_port`.
pub fn serve(listener: std::net::TcpListener, vnc_port: u16) -> Result<()> {
    listener.set_nonblocking(true)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("start the viewer relay")?;
    std::thread::spawn(move || {
        runtime.block_on(async move {
            let Ok(listener) = TcpListener::from_std(listener) else {
                return;
            };
            loop {
                match listener.accept().await {
                    Ok((client, _)) => {
                        // A viewer that goes away ends its relay, nothing else.
                        tokio::spawn(relay(client, vnc_port));
                    }
                    Err(_) => tokio::time::sleep(std::time::Duration::from_millis(100)).await,
                }
            }
        });
    });
    Ok(())
}

async fn relay(client: TcpStream, vnc_port: u16) -> Result<()> {
    // noVNC may ask for the `binary` subprotocol, and a browser wants what it asked for.
    #[allow(clippy::result_large_err)] // the callback's signature is the library's
    let protocol = |req: &Request, mut res: Response| {
        const NAME: &str = "Sec-WebSocket-Protocol";
        let binary = req.headers().get_all(NAME).iter().any(|v| {
            v.to_str()
                .is_ok_and(|v| v.split(',').any(|p| p.trim() == "binary"))
        });
        if binary {
            res.headers_mut()
                .insert(NAME, HeaderValue::from_static("binary"));
        }
        Ok(res)
    };
    let ws = tokio_tungstenite::accept_hdr_async(client, protocol).await?;
    let vnc = TcpStream::connect(("127.0.0.1", vnc_port)).await?;
    let _ = vnc.set_nodelay(true);
    let (mut to_browser, mut from_browser) = ws.split();
    let (mut from_vnc, mut to_vnc) = vnc.into_split();
    let down = async {
        let mut buf = vec![0; 64 * 1024];
        loop {
            let n = from_vnc.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            to_browser
                .send(Message::Binary(buf[..n].to_vec().into()))
                .await?;
        }
        let _ = to_browser.close().await;
        anyhow::Ok(())
    };
    let up = async {
        while let Some(msg) = from_browser.next().await {
            match msg? {
                Message::Binary(b) => to_vnc.write_all(&b).await?,
                Message::Close(_) => break,
                _ => {}
            }
        }
        anyhow::Ok(())
    };
    tokio::select! { r = down => r, r = up => r }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    #[tokio::test]
    async fn relays_both_ways_and_keeps_the_subprotocol() {
        // An echo server stands in for the VNC one.
        let vnc = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let vnc_port = vnc.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let (mut s, _) = vnc.accept().await.unwrap();
                tokio::spawn(async move {
                    s.write_all(b"RFB 003.008\n").await.unwrap();
                    let (mut r, mut w) = s.split();
                    let _ = tokio::io::copy(&mut r, &mut w).await;
                });
            }
        });
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let url = format!("ws://127.0.0.1:{}/", listener.local_addr().unwrap().port());
        serve(listener, vnc_port).unwrap();
        for protocol in [None, Some("binary")] {
            let mut req = url.as_str().into_client_request().unwrap();
            if let Some(p) = protocol {
                req.headers_mut()
                    .insert("Sec-WebSocket-Protocol", HeaderValue::from_static(p));
            }
            let (mut ws, res) = tokio_tungstenite::connect_async(req).await.unwrap();
            let got = res.headers().get("Sec-WebSocket-Protocol");
            assert_eq!(got.map(|v| v.to_str().unwrap()), protocol);
            let first = ws.next().await.unwrap().unwrap();
            assert_eq!(first.into_data().as_ref(), b"RFB 003.008\n");
            ws.send(Message::Binary(vec![0, 255, 7].into()))
                .await
                .unwrap();
            let echo = ws.next().await.unwrap().unwrap();
            assert_eq!(echo.into_data().as_ref(), [0, 255, 7]);
        }
    }
}
