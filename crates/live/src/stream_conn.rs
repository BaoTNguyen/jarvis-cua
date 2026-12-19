//! Client side of the jarvis-mcp change-gated video / barge-in stream: a Unix socket where the OS
//! has them, and a token-authenticated loopback TCP connection everywhere (Windows, macOS, Linux).

use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
#[cfg(unix)]
use std::os::unix::net::UnixStream;

pub enum StreamConn {
    #[cfg(unix)]
    Unix(UnixStream),
    Tcp(TcpStream),
}

impl StreamConn {
    /// `tcp:<host>:<port>/<token>` connects over loopback TCP and authenticates; anything else
    /// is a Unix socket path.
    pub fn connect(addr: &str) -> io::Result<Self> {
        if let Some(rest) = addr.strip_prefix("tcp:") {
            let (hostport, token) = rest
                .split_once('/')
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "tcp stream address needs /<token>"))?;
            let mut s = TcpStream::connect(hostport)?;
            let _ = s.set_nodelay(true);
            writeln!(s, "{}", serde_json::json!({"type": "hello", "token": token}))?;
            s.flush()?;
            return Ok(Self::Tcp(s));
        }
        #[cfg(unix)]
        {
            Ok(Self::Unix(UnixStream::connect(addr)?))
        }
        #[cfg(not(unix))]
        {
            Err(io::Error::new(io::ErrorKind::Unsupported, "Unix sockets are unavailable; use a tcp: address"))
        }
    }

    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(match self {
            #[cfg(unix)]
            Self::Unix(s) => Self::Unix(s.try_clone()?),
            Self::Tcp(s) => Self::Tcp(s.try_clone()?),
        })
    }
}

impl Read for StreamConn {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            #[cfg(unix)]
            Self::Unix(s) => s.read(buf),
            Self::Tcp(s) => s.read(buf),
        }
    }
}

impl Write for StreamConn {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            #[cfg(unix)]
            Self::Unix(s) => s.write(buf),
            Self::Tcp(s) => s.write(buf),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            #[cfg(unix)]
            Self::Unix(s) => s.flush(),
            Self::Tcp(s) => s.flush(),
        }
    }
}

/// 128 bits of per-process randomness as hex (std's `RandomState` is OS-seeded).
pub fn random_token() -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut out = String::new();
    for i in 0..2u64 {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u64(i ^ u64::from(std::process::id()));
        out.push_str(&format!("{:016x}", h.finish()));
    }
    out
}

/// Where this session's stream lives: a Unix socket under /tmp on Unix, else loopback TCP on a
/// free port with a fresh token.
pub fn default_address(pid: u32) -> String {
    #[cfg(unix)]
    {
        format!("/tmp/jarvis-stream-{pid}.sock")
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        let port = TcpListener::bind("127.0.0.1:0")
            .ok()
            .and_then(|l| l.local_addr().ok())
            .map(|a| a.port())
            .unwrap_or(48765);
        format!("tcp:127.0.0.1:{port}/{}", random_token())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead;

    #[test]
    fn tokens_are_long_and_unique() {
        let (a, b) = (random_token(), random_token());
        assert_eq!(a.len(), 32);
        assert_ne!(a, b);
    }

    #[test]
    fn tcp_client_sends_hello_with_token_first() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let t = std::thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            let mut line = String::new();
            io::BufReader::new(s).read_line(&mut line).unwrap();
            line
        });
        let _c = StreamConn::connect(&format!("tcp:127.0.0.1:{port}/abcdef0123456789")).unwrap();
        let hello: serde_json::Value = serde_json::from_str(&t.join().unwrap()).unwrap();
        assert_eq!(hello["type"], "hello");
        assert_eq!(hello["token"], "abcdef0123456789");
    }

    #[test]
    fn tcp_address_without_token_is_rejected() {
        assert!(StreamConn::connect("tcp:127.0.0.1:1").is_err());
    }
}
