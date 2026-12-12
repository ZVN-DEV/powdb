//! Real TCP server fixture for the CLI integration tests.

use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const CLI_BIN: &str = env!("CARGO_BIN_EXE_powdb-cli");

/// Cargo only exposes CARGO_BIN_EXE for this crate's own binaries. Never
/// silently skip remote coverage when the sibling server hasn't been built.
pub fn server_command(data_dir: &Path) -> Command {
    let server =
        Path::new(CLI_BIN).with_file_name(format!("powdb-server{}", std::env::consts::EXE_SUFFIX));
    assert!(
        server.exists(),
        "powdb-server is not built. Run `cargo build -p powdb-server` or \
         `cargo test --workspace`. Looked for {}",
        server.display()
    );
    let mut cmd = Command::new(server);
    cmd.arg("--data-dir").arg(data_dir);
    cmd
}

pub struct ServerGuard {
    child: Child,
    port_file: PathBuf,
}

impl Drop for ServerGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.port_file);
    }
}

/// Let the OS assign a port and read it back from the server. Probing a free
/// port and re-binding it would race other concurrently running tests.
pub fn spawn_server(mut cmd: Command, publish_timeout: Duration) -> (ServerGuard, u16) {
    // Parallel tests in one process can observe the same clock tick.
    static NEXT_PORT_FILE: AtomicUsize = AtomicUsize::new(0);
    let port_file = std::env::temp_dir().join(format!(
        "powdb_cli_ports_{}_{}_{}",
        std::process::id(),
        NEXT_PORT_FILE.fetch_add(1, Ordering::Relaxed),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let child = cmd
        .args(["--port", "0", "--port-file"])
        .arg(&port_file)
        .spawn()
        .expect("failed to spawn powdb-server");
    // Guard the process during startup too, including both timeout paths.
    let mut server = ServerGuard { child, port_file };
    let deadline = Instant::now() + publish_timeout;
    while !server
        .port_file
        .try_exists()
        .expect("check server port file")
    {
        if let Some(status) = server.child.try_wait().expect("check powdb-server status") {
            panic!("powdb-server exited before publishing its bound port: {status}");
        }
        assert!(
            Instant::now() < deadline,
            "powdb-server did not publish its bound port within {publish_timeout:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    // Publication is an atomic rename, so a malformed file is not a partial write.
    let text = std::fs::read_to_string(&server.port_file).expect("read server port file");
    let port = text
        .lines()
        .find_map(|line| line.strip_prefix("port="))
        .expect("missing port in server port file")
        .parse::<u16>()
        .expect("invalid port in server port file");
    let deadline = Instant::now() + Duration::from_secs(10);
    while let Err(err) = TcpStream::connect(("127.0.0.1", port)) {
        assert!(
            Instant::now() < deadline,
            "server did not start listening on port {port}: {err}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    (server, port)
}
