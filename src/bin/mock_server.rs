//! A mock `/v1/systemone` server for local testing of the `rone` CLI.
//!
//! Serves the deterministic answers from `rone::mock` in place of a real
//! System One model, so the full CLI path (request, network, rendering,
//! exit codes) can be exercised without an inference server.
//!
//! Usage:
//!
//!     cargo run --bin mock_server                 # http://127.0.0.1:8123
//!     RONE_MOCK_PORT=9000 cargo run --bin mock_server

use std::net::SocketAddr;

use tokio::net::TcpListener;

use rone::mock::mock_router;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let port: u16 = std::env::var("RONE_MOCK_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(8123);
    let app = mock_router();
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let listener = TcpListener::bind(addr).await?;
    println!("rone mock server: http://{addr} (POST /v1/systemone, GET /v1/models)");
    axum::serve(listener, app).await?;
    Ok(())
}
