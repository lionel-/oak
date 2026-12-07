use serde_json::Value;
use tokio::io::split;
use tokio::io::AsyncBufReadExt;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::io::BufReader;
use tokio::io::DuplexStream;
use tokio::io::ReadHalf;
use tokio::io::WriteHalf;

/// The client end of an in-memory LSP transport, framing JSON-RPC messages
/// with `Content-Length` headers. Shutting down `write` gives the server
/// input EOF.
pub struct WireClient {
    read: BufReader<ReadHalf<DuplexStream>>,
    pub write: WriteHalf<DuplexStream>,
}

impl WireClient {
    pub fn new(stream: DuplexStream) -> Self {
        let (read, write) = split(stream);
        Self {
            read: BufReader::new(read),
            write,
        }
    }

    pub async fn send(&mut self, message: Value) {
        let body = message.to_string();
        let frame = format!("Content-Length: {}\r\n\r\n{body}", body.len());
        self.write.write_all(frame.as_bytes()).await.unwrap();
    }

    /// Return the next response or server request, skipping notifications.
    pub async fn response(&mut self) -> Value {
        loop {
            let mut header = String::new();
            self.read.read_line(&mut header).await.unwrap();
            let len: usize = header
                .strip_prefix("Content-Length: ")
                .unwrap()
                .trim_end()
                .parse()
                .unwrap();
            header.clear();
            self.read.read_line(&mut header).await.unwrap();
            assert_eq!(header, "\r\n");
            let mut body = vec![0; len];
            self.read.read_exact(&mut body).await.unwrap();
            let message: Value = serde_json::from_slice(&body).unwrap();
            if message.get("id").is_some() {
                return message;
            }
        }
    }
}
