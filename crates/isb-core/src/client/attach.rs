//! A live Incus console. Dropping its websockets detaches the client.
use super::*;
use serde_json::json;
use tungstenite::{Message, WebSocket};

pub struct Console {
    data: WebSocket<UnixStream>,
    control: WebSocket<UnixStream>,
}

impl Client {
    pub fn attach_console(&self, name: &str, width: u16, height: u16) -> Result<Console> {
        let path = format!("/1.0/instances/{}/console", encode_segment(name));
        let body = json!({"type":"console","width":width,"height":height});
        let Reply::Async {
            operation,
            metadata,
        } = self.request("POST", &path, Some(&body), self.timeouts.request)?
        else {
            return Err(Error::Protocol("expected console operation".into()));
        };
        let meta = &metadata["metadata"];
        let fds = meta.get("fds").unwrap_or(meta);
        let connect = |key: &str| {
            self.websocket(
                &operation,
                fds[key]
                    .as_str()
                    .ok_or_else(|| Error::Protocol(format!("missing console channel {key}")))?,
            )
        };
        let control = connect("control")?;
        let data = connect("0")?;
        data.get_ref()
            .set_read_timeout(Some(Duration::from_millis(1)))?;
        Ok(Console { control, data })
    }
}

impl Console {
    pub fn input(&mut self, data: &[u8]) -> Result<()> {
        self.data
            .send(Message::binary(data.to_vec()))
            .map_err(|e| Error::WebSocket(e.to_string()))
    }
    pub fn resize(&mut self, width: u16, height: u16) -> Result<()> {
        let msg = json!({"command":"window-resize","args":{"width":width.to_string(),"height":height.to_string()}});
        self.control
            .send(Message::text(msg.to_string()))
            .map_err(|e| Error::WebSocket(e.to_string()))
    }
    /// None on disconnect, empty while idle.
    pub fn poll(&mut self) -> Result<Option<Vec<u8>>> {
        match self.data.read() {
            Ok(Message::Binary(b)) => Ok(Some(b.to_vec())),
            Ok(Message::Close(_)) | Err(tungstenite::Error::ConnectionClosed) => Ok(None),
            Ok(_) => Ok(Some(Vec::new())),
            Err(tungstenite::Error::Io(e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                Ok(Some(Vec::new()))
            }
            Err(e) => Err(Error::WebSocket(e.to_string())),
        }
    }
}
