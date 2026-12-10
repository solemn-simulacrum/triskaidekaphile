//! The worker protocol through nix-grpc-store's `NixRemote.Connect`
//! (github:Mic92/nix-grpc-store, proto/nix_remote.proto): a bidirectional
//! stream that carries the bytes `nix-daemon --stdio` would exchange, which
//! the server hands to the daemon behind it. So `Connection` speaks to it as
//! it does to a socket, through the `Read`/`Write` pair here.
//!
//! Each direction is one zstd stream cut into `Chunk` messages, and each
//! chunk ends on a flush boundary: the protocol is request and reply, so
//! nothing may sit in a compressor waiting for more.
//!
//! The crate is threads and blocking IO. tonic is async, so the grpc side
//! runs on one small tokio runtime for the process, and every host's
//! HTTP/2 channel lives there, shared by every connection to that host:
//! a new `Connection` is a new stream on it, not a new TCP or TLS
//! handshake. Bounded channels connect the blocking side to the async one.

use std::collections::HashMap;
use std::fmt;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::task::AbortHandle;
use tonic::transport::{
    Certificate, Channel, ClientTlsConfig, Endpoint as TonicEndpoint, Identity,
};
use zstd_safe::{CCtx, CParameter, DCtx, InBuffer, OutBuffer};

mod proto {
    #![allow(clippy::all, clippy::pedantic)]
    tonic::include_proto!("nix.remote");
}
use proto::Chunk;
use proto::nix_remote_client::NixRemoteClient;

/// A `grpc://host:port` store, with how to secure the channel.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Endpoint {
    /// A name or an address, without the brackets of an IPv6 one.
    pub host: String,
    pub port: u16,
    pub tls: Tls,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Tls {
    /// `?insecure=1`, as nix-grpc-store's own client spells it: plaintext,
    /// for a server on loopback or a network that is private already.
    Off,
    On {
        /// The CA the server's certificate must chain to; the system's
        /// roots without one.
        ca: Option<PathBuf>,
        /// A client certificate, for a server that asks for one: the
        /// `Connect` tunnel needs the `trusted` role, which a server only
        /// gives an identified client (or every client, with
        /// `--trust-clients` and no client CA).
        client: Option<ClientCert>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ClientCert {
    pub cert: PathBuf,
    pub key: PathBuf,
}

impl Endpoint {
    /// What follows `grpc://`: `host:port[?insecure=1]`, or with TLS
    /// `[?ca-cert=PEM][&client-cert=PEM&client-key=PEM]`, the parameter names
    /// nix-grpc-store's client uses.
    pub fn parse(rest: &str) -> Result<Endpoint, String> {
        let (authority, query) = rest.split_once('?').unwrap_or((rest, ""));
        let authority = authority.trim_end_matches('/');
        let (host, port) = match authority.strip_prefix('[') {
            Some(v6) => v6.split_once("]:").ok_or("an IPv6 host needs a port")?,
            None => {
                let (host, port) = authority
                    .rsplit_once(':')
                    .ok_or("a grpc store needs a port")?;
                // `fd00::1:50051` could be either; brackets say which
                if host.contains(':') {
                    return Err(format!("an IPv6 host goes in brackets: '[{host}]:{port}'"));
                }
                (host, port)
            }
        };
        if host.is_empty() || host.contains(['@', '/', ' ']) {
            return Err(format!("bad host '{host}'"));
        }
        let port: u16 = port
            .parse()
            .ok()
            .filter(|&p| p != 0)
            .ok_or_else(|| format!("bad port '{port}'"))?;
        let mut insecure = false;
        let (mut ca, mut cert, mut key) = (None, None, None);
        for kv in query.split('&').filter(|s| !s.is_empty()) {
            match kv.split_once('=') {
                Some(("insecure", "1" | "true")) => insecure = true,
                Some(("insecure", "0" | "false")) => insecure = false,
                Some(("ca-cert", v)) => ca = Some(PathBuf::from(super::percent_decode(v))),
                Some(("client-cert", v)) => cert = Some(PathBuf::from(super::percent_decode(v))),
                Some(("client-key", v)) => key = Some(PathBuf::from(super::percent_decode(v))),
                _ => return Err(format!("unknown parameter '{kv}'")),
            }
        }
        let client = match (cert, key) {
            (Some(cert), Some(key)) => Some(ClientCert { cert, key }),
            (None, None) => None,
            _ => return Err("client-cert and client-key go together".into()),
        };
        let tls = match (insecure, ca, client) {
            (true, None, None) => Tls::Off,
            (true, _, _) => return Err("insecure=1 takes no certificates".into()),
            (false, ca, client) => Tls::On { ca, client },
        };
        Ok(Endpoint {
            host: host.to_string(),
            port,
            tls,
        })
    }

    fn uri(&self) -> String {
        let scheme = match self.tls {
            Tls::Off => "http",
            Tls::On { .. } => "https",
        };
        match self.host.contains(':') {
            true => format!("{scheme}://[{}]:{}", self.host, self.port),
            false => format!("{scheme}://{}:{}", self.host, self.port),
        }
    }
}

impl fmt::Display for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.uri())
    }
}

/// Small: it moves bytes between a few hundred streams at most, and
/// compression happens on the callers' threads.
fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("grpc")
            .enable_all()
            .build()
            .expect("starting the grpc runtime")
    })
}

/// The host's channel, connected on first use. Each host has its own lock,
/// so an unreachable one costs only its own connect timeout, and twenty
/// connections opened at once to a new host wait for one channel instead
/// of making twenty.
fn channel(ep: &Endpoint) -> io::Result<Channel> {
    type Slot = Arc<Mutex<Option<Channel>>>;
    static CHANNELS: OnceLock<Mutex<HashMap<Endpoint, Slot>>> = OnceLock::new();
    let slot = CHANNELS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(ep.clone())
        .or_default()
        .clone();
    let mut slot = slot.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(c) = slot.as_ref() {
        // tonic reconnects a channel whose connection broke, on its next call
        return Ok(c.clone());
    }
    let endpoint = configure(ep).map_err(|e| io::Error::other(format!("{ep}: {e}")))?;
    let c = runtime().block_on(endpoint.connect()).map_err(|e| {
        io::Error::new(
            io::ErrorKind::ConnectionRefused,
            format!("{ep}: {}", chain(&e)),
        )
    })?;
    *slot = Some(c.clone());
    Ok(c)
}

/// Timeouts as ssh's (`super::SSH_OPTIONS`): an unreachable host fails within
/// 10 s, and one that vanishes mid-build is dropped after HTTP/2 pings go
/// unanswered, even while the build says nothing. 20 s is what the server's
/// own pings use (its `keepalive.hh`), and it accepts pings that often.
fn configure(ep: &Endpoint) -> Result<TonicEndpoint, String> {
    let mut e = TonicEndpoint::from_shared(ep.uri())
        .map_err(|e| e.to_string())?
        .connect_timeout(Duration::from_secs(10))
        .http2_keep_alive_interval(Duration::from_secs(20))
        .keep_alive_timeout(Duration::from_secs(20))
        .keep_alive_while_idle(true)
        .tcp_nodelay(true)
        // NARs stream through here; h2's default 64 KiB window would cap a
        // copy at 64 KiB per round trip
        .http2_adaptive_window(true);
    if let Tls::On { ca, client } = &ep.tls {
        let mut tls = ClientTlsConfig::new().domain_name(ep.host.clone());
        tls = match ca {
            Some(p) => tls.ca_certificate(Certificate::from_pem(read(p)?)),
            None => tls.with_native_roots(),
        };
        if let Some(c) = client {
            tls = tls.identity(Identity::from_pem(read(&c.cert)?, read(&c.key)?));
        }
        e = e.tls_config(tls).map_err(|e| chain(&e))?;
    }
    Ok(e)
}

fn read(p: &PathBuf) -> Result<Vec<u8>, String> {
    std::fs::read(p).map_err(|e| format!("{}: {e}", p.display()))
}

/// tonic's transport errors say "transport error" and keep the cause below.
fn chain(e: &dyn std::error::Error) -> String {
    let mut s = e.to_string();
    let mut cause = e.source();
    while let Some(c) = cause {
        s.push_str(": ");
        s.push_str(&c.to_string());
        cause = c.source();
    }
    s
}

/// Chunks in flight each way between the blocking side and the stream.
/// Each is at most `CHUNK` before compression, so this bounds what one
/// connection buffers.
const QUEUE: usize = 4;

/// What one chunk carries before compression at most: what the server's
/// pump sends at most too (its `kChunkSize`).
const CHUNK: usize = 256 << 10;

/// A `Connect` call: its two ends, and the handle that ends it.
pub struct Stream {
    pub to: Writer,
    pub from: Reader,
    pub call: Call,
}

/// Ends the call. Dropping the task drops the response stream, which
/// resets the HTTP/2 stream (RST_STREAM CANCEL). The server then stops
/// reading it and shuts the daemon socket down, which is what the daemon
/// notices as its client gone.
#[derive(Clone)]
pub struct Call(AbortHandle);

impl Call {
    pub fn cancel(&self) {
        self.0.abort();
    }
}

pub fn connect(ep: &Endpoint) -> io::Result<Stream> {
    let channel = channel(ep)?;
    let (to_tx, to_rx) = mpsc::channel::<Chunk>(QUEUE);
    let (from_tx, from_rx) = mpsc::channel::<Result<Vec<u8>, tonic::Status>>(QUEUE);
    let task = runtime().spawn(async move {
        // the server's chunks are at most CHUNK compressed, well under the
        // default 4 MiB, but a server is free to send larger ones
        let mut client = NixRemoteClient::new(channel).max_decoding_message_size(64 << 20);
        let request = tokio_stream::wrappers::ReceiverStream::new(to_rx);
        // resolves on the server's first message, which comes once the
        // handshake the writer sends has reached the daemon
        let mut replies = match client.connect(request).await {
            Ok(r) => r.into_inner(),
            Err(s) => {
                let _ = from_tx.send(Err(s)).await;
                return;
            }
        };
        loop {
            match replies.message().await {
                Ok(Some(c)) => {
                    if from_tx.send(Ok(c.data)).await.is_err() {
                        return;
                    }
                }
                Ok(None) => return,
                Err(s) => {
                    let _ = from_tx.send(Err(s)).await;
                    return;
                }
            }
        }
    });
    Ok(Stream {
        to: Writer {
            tx: to_tx,
            enc: Encoder::new(),
            raw: Vec::with_capacity(CHUNK),
        },
        from: Reader {
            rx: from_rx,
            dec: Decoder::new(),
            label: ep.to_string(),
        },
        call: Call(task.abort_handle()),
    })
}

/// The client's half: bytes collect until a flush, or until a chunk's
/// worth, and go out as one compressed chunk.
pub struct Writer {
    tx: mpsc::Sender<Chunk>,
    enc: Encoder,
    raw: Vec<u8>,
}

impl Writer {
    fn ship(&mut self) -> io::Result<()> {
        if self.raw.is_empty() {
            return Ok(());
        }
        let data = self.enc.chunk(&self.raw)?;
        self.raw.clear();
        self.tx
            .blocking_send(Chunk { data })
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "grpc stream closed"))
    }
}

impl Write for Writer {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let n = data.len().min(CHUNK - self.raw.len());
        self.raw.extend_from_slice(&data[..n]);
        if self.raw.len() == CHUNK {
            self.ship()?;
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.ship()
    }
}

/// The server's half, decompressed as it is read.
pub struct Reader {
    rx: mpsc::Receiver<Result<Vec<u8>, tonic::Status>>,
    dec: Decoder,
    label: String,
}

impl Read for Reader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if let Some(n) = self.dec.read(buf)? {
                return Ok(n);
            }
            match self.rx.blocking_recv() {
                // the call ended, cleanly or cut: as a socket's EOF
                None => return Ok(0),
                Some(Ok(data)) => self.dec.push(data),
                Some(Err(s)) => {
                    return Err(io::Error::other(format!(
                        "{}: {:?}: {}",
                        self.label,
                        s.code(),
                        s.message()
                    )));
                }
            }
        }
    }
}

fn zstd_err(code: usize) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("zstd: {}", zstd_safe::get_error_name(code)),
    )
}

/// One direction's zstd stream, cut at flush points.
struct Encoder(CCtx<'static>);

impl Encoder {
    fn new() -> Encoder {
        let mut c = CCtx::create();
        // the server's level: on loopback as much as across a network, the
        // bytes saved outweigh the cpu, and incompressible NARs cost a few
        // percent
        c.set_parameter(CParameter::CompressionLevel(1))
            .expect("zstd level 1");
        Encoder(c)
    }

    /// `raw` compressed and flushed, so the peer can decode all of it from
    /// this chunk and those before it.
    fn chunk(&mut self, raw: &[u8]) -> io::Result<Vec<u8>> {
        let mut out = Vec::with_capacity(zstd_safe::compress_bound(raw.len()) + 64);
        let mut input = InBuffer::around(raw);
        loop {
            if out.capacity() == out.len() {
                out.reserve(CCtx::out_size());
            }
            let len = out.len();
            let mut o = OutBuffer::around_pos(&mut out, len);
            let left = self
                .0
                .compress_stream2(
                    &mut o,
                    &mut input,
                    zstd_safe::zstd_sys::ZSTD_EndDirective::ZSTD_e_flush,
                )
                .map_err(zstd_err)?;
            if left == 0 && input.pos() == raw.len() {
                return Ok(out);
            }
        }
    }
}

/// The other direction's: chunks in, bytes out. Holds the chunk being read
/// and whether the decoder may still have output from it.
struct Decoder {
    d: DCtx<'static>,
    chunk: Vec<u8>,
    pos: usize,
    /// The last call filled the caller's buffer, so zstd may hold more
    /// output without any more input. Asking the network for more then
    /// would wait for a reply to a request not yet sent.
    pending: bool,
}

impl Decoder {
    fn new() -> Decoder {
        Decoder {
            d: DCtx::create(),
            chunk: Vec::new(),
            pos: 0,
            pending: false,
        }
    }

    fn push(&mut self, chunk: Vec<u8>) {
        self.chunk = chunk;
        self.pos = 0;
    }

    /// Bytes into `buf`, or `None` when this chunk is spent and the next is
    /// needed.
    fn read(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>> {
        if buf.is_empty() {
            return Ok(Some(0));
        }
        while self.pos < self.chunk.len() || self.pending {
            let mut input = InBuffer::around(&self.chunk[self.pos..]);
            let mut out = OutBuffer::around(buf);
            self.d
                .decompress_stream(&mut out, &mut input)
                .map_err(zstd_err)?;
            self.pos += input.pos();
            let n = out.pos();
            self.pending = n == buf.len();
            if n > 0 {
                return Ok(Some(n));
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Decodes `chunks` as the server's pump does: one stream, fed chunk by
    /// chunk, read in pieces of `piece` bytes.
    fn decode(chunks: &[Vec<u8>], piece: usize) -> Vec<u8> {
        let mut d = Decoder::new();
        let mut out = Vec::new();
        let mut buf = vec![0; piece];
        for c in chunks {
            d.push(c.clone());
            while let Some(n) = d.read(&mut buf).unwrap() {
                out.extend_from_slice(&buf[..n]);
            }
        }
        out
    }

    #[test]
    fn each_chunk_decodes_without_the_next() {
        let mut e = Encoder::new();
        let mut d = Decoder::new();
        let mut buf = vec![0; 1 << 16];
        // a request, its reply read, then the next request: every chunk
        // must give all its bytes before anything after it exists
        for msg in [&b"nixc"[..], b"\x26\0\0\0\0\0\0\0", &[7u8; 5000][..]] {
            d.push(e.chunk(msg).unwrap());
            let mut got = Vec::new();
            while let Some(n) = d.read(&mut buf).unwrap() {
                got.extend_from_slice(&buf[..n]);
            }
            assert_eq!(got, msg);
        }
    }

    #[test]
    fn a_reader_smaller_than_a_chunk_gets_all_of_it() {
        let mut e = Encoder::new();
        // compressible, so one small chunk holds far more than one read
        let raw: Vec<u8> = (0..200_000u32).map(|i| (i % 7) as u8).collect();
        let chunks = vec![
            e.chunk(&raw[..150_000]).unwrap(),
            e.chunk(&raw[150_000..]).unwrap(),
        ];
        assert!(chunks[0].len() < 10_000);
        assert_eq!(decode(&chunks, 4096), raw);
        // a read exactly as large as the output: zstd may still hold some
        let mut e = Encoder::new();
        let chunk = e.chunk(&[1u8; 8192]).unwrap();
        assert_eq!(decode(&[chunk], 8192), vec![1u8; 8192]);
    }

    #[test]
    fn interoperates_with_one_zstd_stream() {
        // the server decodes with plain ZSTD_decompressStream over the
        // concatenation; so must the chunks concatenated decode as one
        let mut e = Encoder::new();
        let parts: Vec<Vec<u8>> = (0..5).map(|i| vec![i as u8; 1000 * (i + 1)]).collect();
        let whole: Vec<u8> = parts.iter().flat_map(|p| e.chunk(p).unwrap()).collect();
        let expect: Vec<u8> = parts.concat();
        let mut d = DCtx::create();
        let mut out = vec![0u8; expect.len() + 16];
        let mut o = OutBuffer::around(&mut out[..]);
        let mut i = InBuffer::around(&whole);
        while i.pos() < whole.len() {
            d.decompress_stream(&mut o, &mut i).unwrap();
        }
        let n = o.pos();
        assert_eq!(&out[..n], &expect[..]);
    }

    #[test]
    fn a_writer_ships_on_flush_and_at_a_chunks_worth() {
        let (tx, mut rx) = mpsc::channel(16);
        let mut w = Writer {
            tx,
            enc: Encoder::new(),
            raw: Vec::new(),
        };
        w.write_all(b"hello").unwrap();
        assert!(rx.try_recv().is_err(), "nothing goes before a flush");
        w.flush().unwrap();
        w.flush().unwrap();
        let mut chunks = vec![rx.try_recv().unwrap().data];
        assert!(rx.try_recv().is_err(), "an empty flush sends nothing");
        let big = vec![3u8; CHUNK + 10];
        w.write_all(&big).unwrap();
        chunks.push(rx.try_recv().unwrap().data);
        w.flush().unwrap();
        chunks.push(rx.try_recv().unwrap().data);
        let mut expect = b"hello".to_vec();
        expect.extend_from_slice(&big);
        assert_eq!(decode(&chunks, 1000), expect);
        drop(rx);
        w.write_all(b"x").unwrap();
        assert_eq!(w.flush().unwrap_err().kind(), io::ErrorKind::BrokenPipe);
    }

    #[test]
    fn urls() {
        let e = Endpoint::parse("luna:50051?insecure=1").unwrap();
        assert_eq!(
            e,
            Endpoint {
                host: "luna".into(),
                port: 50051,
                tls: Tls::Off
            }
        );
        assert_eq!(e.uri(), "http://luna:50051");
        let e = Endpoint::parse("[::1]:7/").unwrap();
        assert_eq!(e.host, "::1");
        assert_eq!(e.uri(), "https://[::1]:7");
        let e =
            Endpoint::parse("b.example:1?ca-cert=/c%20a.pem&client-cert=/c&client-key=/k").unwrap();
        assert_eq!(
            e.tls,
            Tls::On {
                ca: Some("/c a.pem".into()),
                client: Some(ClientCert {
                    cert: "/c".into(),
                    key: "/k".into()
                })
            }
        );
        for bad in [
            "luna",
            "luna:",
            "luna:0",
            "luna:70000",
            ":50051",
            "u@luna:1",
            "[::1]",
            "fd00::1:50051",
            "luna:1?insecure=1&ca-cert=/c",
            "luna:1?client-cert=/c",
            "luna:1?remote-store=/x",
        ] {
            assert!(Endpoint::parse(bad).is_err(), "{bad}");
        }
    }
}
