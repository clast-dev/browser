//! A connection to a port of this computer.

use std::io;
use std::net::SocketAddr;

use tokio::net::TcpStream;

/// Connects to `addr`, a loopback address. Where nothing listens it fails at
/// once.
#[cfg(unix)]
pub async fn connect_loopback(addr: SocketAddr) -> io::Result<TcpStream> {
    TcpStream::connect(addr).await
}

#[cfg(windows)]
pub use windows::connect_loopback;

#[cfg(windows)]
mod windows {
    use std::os::windows::io::AsRawSocket as _;
    use std::ptr::null_mut;

    use tokio::net::TcpSocket;
    use windows_sys::Win32::Networking::WinSock::{
        SIO_TCP_INITIAL_RTO, SOCKET, TCP_INITIAL_RTO_NO_SYN_RETRANSMISSIONS,
        TCP_INITIAL_RTO_PARAMETERS, WSAIoctl,
    };

    use super::*;

    /// Connects to `addr`, a loopback address. Where nothing listens it fails
    /// at once: left alone, Windows asks a port that refused again for about
    /// two seconds.
    pub async fn connect_loopback(addr: SocketAddr) -> io::Result<TcpStream> {
        let socket = if addr.is_ipv4() {
            TcpSocket::new_v4()?
        } else {
            TcpSocket::new_v6()?
        };
        ask_once(&socket);
        socket.connect(addr).await
    }

    /// A system that does not know the option only takes longer to refuse.
    fn ask_once(socket: &TcpSocket) {
        let options = TCP_INITIAL_RTO_PARAMETERS {
            // Keep the system's own first timeout.
            Rtt: u16::MAX,
            // The header has it as one byte, -2.
            MaxSynRetransmissions: TCP_INITIAL_RTO_NO_SYN_RETRANSMISSIONS as u8,
        };
        let mut returned = 0;
        // SAFETY: the socket is open, `options` and `returned` outlive the
        // call, and without an OVERLAPPED the call ends before it returns.
        unsafe {
            WSAIoctl(
                socket.as_raw_socket() as SOCKET,
                SIO_TCP_INITIAL_RTO,
                (&raw const options).cast(),
                size_of_val(&options) as u32,
                null_mut(),
                0,
                &mut returned,
                null_mut(),
                None,
            );
        }
    }
}

// macOS does not answer for a port that is bound and not listening. The
// connection times out there instead of being refused.
#[cfg(all(test, not(target_os = "macos")))]
mod tests {
    use std::time::{Duration, Instant};

    use tokio::net::TcpSocket;

    use super::*;

    #[tokio::test]
    async fn a_closed_port_refuses_at_once_and_an_open_one_answers() {
        for (socket, local) in [
            (TcpSocket::new_v4().unwrap(), "127.0.0.1:0"),
            (TcpSocket::new_v6().unwrap(), "[::1]:0"),
        ] {
            // Bound, so that nobody else gets the port, but not listening yet.
            socket.bind(local.parse().unwrap()).unwrap();
            let addr = socket.local_addr().unwrap();
            // The quickest of a few: a busy machine can hold up any one.
            let mut quickest = Duration::MAX;
            for _ in 0..5 {
                let started = Instant::now();
                let refused = connect_loopback(addr).await.unwrap_err();
                assert_eq!(refused.kind(), io::ErrorKind::ConnectionRefused);
                quickest = quickest.min(started.elapsed());
            }
            assert!(
                quickest < Duration::from_millis(500),
                "{addr}: {quickest:?}"
            );
            let _listener = socket.listen(1).unwrap();
            connect_loopback(addr).await.unwrap();
        }
    }
}
