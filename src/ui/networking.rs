use std::net::{SocketAddr, TcpStream};
use std::thread;
use std::time::Duration;
use tungstenite::{client, Message};

const WS_ENDPOINT_ADDR: &str = "127.0.0.1:9002";
const WS_ENDPOINT_URL: &str = "ws://127.0.0.1:9002";
const WS_TIMEOUT: Duration = Duration::from_secs(2);

pub fn send_ws_command(command: serde_json::Value) {
    thread::spawn(move || send_ws_command_blocking(command));
}

fn send_ws_command_blocking(command: serde_json::Value) {
    tracing::debug!("Connecting to WebSocket at {WS_ENDPOINT_URL} ...");
    let addr: SocketAddr = WS_ENDPOINT_ADDR.parse().unwrap();
    let stream = match TcpStream::connect_timeout(&addr, WS_TIMEOUT) {
        Ok(s) => s,
        Err(e) => {
            tracing::debug!("Failed to connect to WebSocket TCP socket: {}", e);
            return;
        }
    };
    let _ = stream.set_read_timeout(Some(WS_TIMEOUT));
    let _ = stream.set_write_timeout(Some(WS_TIMEOUT));

    match client(WS_ENDPOINT_URL, stream) {
        Ok((mut socket, _)) => write_and_read_response(&mut socket, &command),
        Err(e) => tracing::debug!("Failed to handshake WebSocket: {}", e),
    }
}

fn write_and_read_response(
    socket: &mut tungstenite::WebSocket<TcpStream>,
    command: &serde_json::Value,
) {
    tracing::debug!("Connected to WebSocket.");
    if let Err(e) = socket.send(Message::Text(command.to_string())) {
        tracing::debug!("WebSocket write error: {}", e);
        return;
    }
    match socket.read() {
        Ok(msg) => tracing::debug!("WebSocket received: {}", msg),
        Err(e) => tracing::debug!("WebSocket read error: {}", e),
    }
    let _ = socket.close(None);
}
