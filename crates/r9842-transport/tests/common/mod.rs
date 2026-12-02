#![allow(dead_code)]

use std::io;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::task::JoinHandle;

pub struct TestCert {
    pub cert_pem: String,
    pub key_pem: String,
}

/// Generates a self-signed certificate for `name` with rcgen.
pub fn self_signed(name: &str) -> TestCert {
    let rcgen::CertifiedKey { cert, key_pair } =
        rcgen::generate_simple_self_signed(vec![name.to_owned()]).unwrap();
    TestCert {
        cert_pem: cert.pem(),
        key_pem: key_pair.serialize_pem(),
    }
}

/// Echoes bytes until the peer half-closes.
pub async fn echo<S>(stream: &mut S) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut buf = [0_u8; 1024];
    loop {
        let read = stream.read(&mut buf).await?;
        if read == 0 {
            return Ok(());
        }
        stream.write_all(&buf[..read]).await?;
        stream.flush().await?;
    }
}

/// Awaits a test server task with a hard deadline so a stuck accept cannot
/// hang the test suite.
pub async fn join<T>(handle: JoinHandle<T>) -> T {
    tokio::time::timeout(Duration::from_secs(10), handle)
        .await
        .expect("server task timed out")
        .expect("server task panicked")
}
