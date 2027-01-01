//! Test-only TCP proxy that behaves like a weak network: one-way latency, a
//! byte rate per direction, and a link that goes dark without closing.
use std::{
    net::SocketAddr,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpSocket, TcpStream},
    sync::mpsc,
    time::Instant,
};

pub(crate) struct WeakLink {
    pub(crate) addr: SocketAddr,
    /// While set, bytes are read and thrown away in both directions.
    pub(crate) dark: Arc<AtomicBool>,
}

/// `rate` is in bytes per second; 0 is unlimited.
pub(crate) async fn start(upstream: SocketAddr, delay: Duration, rate: usize) -> WeakLink {
    let socket = TcpSocket::new_v4().unwrap();
    socket.set_recv_buffer_size(64 * 1024).unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let listener: TcpListener = socket.listen(8).unwrap();
    let addr = listener.local_addr().unwrap();
    let dark = Arc::new(AtomicBool::new(false));
    let flag = dark.clone();
    tokio::spawn(async move {
        while let Ok((near, _)) = listener.accept().await {
            let far = TcpStream::connect(upstream).await.unwrap();
            let (near_read, near_write) = near.into_split();
            let (far_read, far_write) = far.into_split();
            forward(near_read, far_write, delay, rate, flag.clone());
            forward(far_read, near_write, delay, rate, flag.clone());
        }
    });
    WeakLink { addr, dark }
}

fn forward(
    mut from: tokio::net::tcp::OwnedReadHalf,
    mut to: tokio::net::tcp::OwnedWriteHalf,
    delay: Duration,
    rate: usize,
    dark: Arc<AtomicBool>,
) {
    let (tx, mut rx) = mpsc::channel::<(Instant, Vec<u8>)>(64);
    tokio::spawn(async move {
        let mut buffer = vec![0; 4096];
        let mut free = Instant::now();
        while let Ok(read @ 1..) = from.read(&mut buffer).await {
            if rate != 0 {
                free = free.max(Instant::now()) + Duration::from_secs_f64(read as f64 / rate as f64);
                tokio::time::sleep_until(free).await;
            }
            if !dark.load(Ordering::SeqCst)
                && tx.send((Instant::now() + delay, buffer[..read].to_vec())).await.is_err()
            {
                break;
            }
        }
    });
    tokio::spawn(async move {
        while let Some((due, bytes)) = rx.recv().await {
            tokio::time::sleep_until(due).await;
            if to.write_all(&bytes).await.is_err() {
                break;
            }
        }
    });
}
