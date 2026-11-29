//! Thin wrapper over axum's `WebSocketUpgrade`/`WebSocket`.
//!
//! The names are kept from when relayed connections were signed, so the
//! WebSocket handlers did not need to change when relay was removed.

use std::{
    borrow::Cow,
    pin::Pin,
    task::{Context, Poll},
};

use axum::{
    extract::{
        FromRequestParts,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::request::Parts,
    response::IntoResponse,
};
use futures_util::{Sink, SinkExt, Stream, StreamExt};

pub struct SignedWsUpgrade {
    ws: WebSocketUpgrade,
}

impl<S> FromRequestParts<S> for SignedWsUpgrade
where
    S: Send + Sync,
{
    type Rejection = axum::extract::ws::rejection::WebSocketUpgradeRejection;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let ws = WebSocketUpgrade::from_request_parts(parts, state).await?;
        Ok(Self { ws })
    }
}

impl SignedWsUpgrade {
    pub fn protocols<I>(mut self, protocols: I) -> Self
    where
        I: IntoIterator,
        I::Item: Into<Cow<'static, str>>,
    {
        self.ws = self.ws.protocols(protocols);
        self
    }

    pub fn on_upgrade<F, Fut>(self, callback: F) -> impl IntoResponse
    where
        F: FnOnce(MaybeSignedWebSocket) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        self.ws.on_upgrade(move |socket| async move {
            callback(MaybeSignedWebSocket { inner: socket }).await;
        })
    }
}

pub struct MaybeSignedWebSocket {
    inner: WebSocket,
}

impl MaybeSignedWebSocket {
    pub async fn send(&mut self, message: Message) -> anyhow::Result<()> {
        SinkExt::send(&mut self.inner, message)
            .await
            .map_err(anyhow::Error::from)
    }

    pub async fn recv(&mut self) -> anyhow::Result<Option<Message>> {
        match self.inner.next().await {
            Some(Ok(msg)) => Ok(Some(msg)),
            Some(Err(e)) => Err(anyhow::Error::from(e)),
            None => Ok(None),
        }
    }

    pub async fn close(&mut self) -> anyhow::Result<()> {
        SinkExt::close(&mut self.inner)
            .await
            .map_err(anyhow::Error::from)
    }
}

impl Stream for MaybeSignedWebSocket {
    type Item = Result<Message, anyhow::Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.get_mut().inner)
            .poll_next(cx)
            .map(|opt| opt.map(|r| r.map_err(anyhow::Error::from)))
    }
}

impl Sink<Message> for MaybeSignedWebSocket {
    type Error = anyhow::Error;

    fn poll_ready(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Pin::new(&mut self.get_mut().inner)
            .poll_ready(cx)
            .map_err(anyhow::Error::from)
    }

    fn start_send(self: Pin<&mut Self>, item: Message) -> Result<(), Self::Error> {
        Pin::new(&mut self.get_mut().inner)
            .start_send(item)
            .map_err(anyhow::Error::from)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Pin::new(&mut self.get_mut().inner)
            .poll_flush(cx)
            .map_err(anyhow::Error::from)
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Pin::new(&mut self.get_mut().inner)
            .poll_close(cx)
            .map_err(anyhow::Error::from)
    }
}

#[cfg(test)]
mod tests {
    use axum::{Router, routing::get};
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::{connect_async, tungstenite::Message as ClientMessage};

    use super::*;

    async fn echo(ws: SignedWsUpgrade) -> impl IntoResponse {
        ws.on_upgrade(|mut socket| async move {
            while let Ok(Some(msg)) = socket.recv().await {
                match msg {
                    Message::Text(_) | Message::Binary(_) => {
                        if socket.send(msg).await.is_err() {
                            break;
                        }
                    }
                    Message::Close(_) => {
                        let _ = socket.close().await;
                        break;
                    }
                    _ => {}
                }
            }
        })
    }

    #[tokio::test]
    async fn local_ws_echoes_and_closes_cleanly() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route("/ws", get(echo));
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let (mut client, _) = connect_async(format!("ws://{addr}/ws")).await.unwrap();

        client
            .send(ClientMessage::Text("hello".into()))
            .await
            .unwrap();
        let reply = client.next().await.unwrap().unwrap();
        assert_eq!(reply, ClientMessage::Text("hello".into()));

        client.close(None).await.unwrap();
        // The server answers the close handshake; the stream then ends without error.
        while let Some(frame) = client.next().await {
            match frame.unwrap() {
                ClientMessage::Close(_) => {}
                other => panic!("unexpected frame after close: {other:?}"),
            }
        }

        server.abort();
    }
}
