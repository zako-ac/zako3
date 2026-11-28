//! A whole protofish4 transfer through the proxy, plus the two failure modes
//! that would otherwise only show up in production.
//!
//! The transfer is the real thing — a real sender, a real receiver, and the
//! relay loop between them on one socket — because what is being checked is
//! that the *return* path works. A test that only asserted frames arrive would
//! pass with every `Ack` and `Nack` in the bin.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio::net::UdpSocket;
use zako3_ae_proxy::relay::{RelayConfig, RouteSource, run};

/// Stands in for Redis. Also counts lookups, which is how the negative-cache
/// behaviour is observable at all.
struct Routes {
    sink: Option<String>,
    lookups: Arc<std::sync::atomic::AtomicUsize>,
    /// How long the "Redis read" takes. Zero in most tests; a real one is a
    /// few milliseconds, which is long enough for a sender's whole opening
    /// burst to land while the route is still unknown.
    lookup_delay: Duration,
}

#[async_trait]
impl RouteSource for Routes {
    async fn lookup(&self, _request_id: &uuid::Uuid) -> Option<String> {
        self.lookups
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if !self.lookup_delay.is_zero() {
            tokio::time::sleep(self.lookup_delay).await;
        }
        self.sink.clone()
    }
}

struct Proxy {
    addr: SocketAddr,
    lookups: Arc<std::sync::atomic::AtomicUsize>,
}

async fn spawn_proxy(sink: Option<SocketAddr>) -> Proxy {
    spawn_proxy_with(sink, Duration::ZERO).await
}

async fn spawn_proxy_with(sink: Option<SocketAddr>, lookup_delay: Duration) -> Proxy {
    let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.expect("bind proxy"));
    let addr = socket.local_addr().expect("proxy addr");
    let lookups = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let routes = Arc::new(Routes {
        sink: sink.map(|a| a.to_string()),
        lookups: Arc::clone(&lookups),
        lookup_delay,
    });
    tokio::spawn(async move {
        let _ = run(
            socket,
            routes,
            RelayConfig {
                max_routes: 16,
                max_negative: 16,
                max_pending: 8192,
                max_pending_per_id: 1024,
                route_idle: Duration::from_secs(60),
                negative_ttl: Duration::from_secs(5),
                lookup_timeout: Duration::from_secs(2),
            },
        )
        .await;
    });
    Proxy { addr, lookups }
}

fn frames(n: usize) -> Vec<(protofish4::TimestampMs, Vec<u8>)> {
    (0..n)
        .map(|i| {
            (
                protofish4::TimestampMs(i as u64 * 20),
                (0..60u8).map(|b| b.wrapping_add(i as u8)).collect(),
            )
        })
        .collect()
}

/// End to end: a tap that only knows the proxy's address delivers a complete,
/// gap-free transfer to a sink it never addresses directly.
///
/// `send_all` emits the 20 frames as a burst, so the whole opening window lands
/// while the route is still resolving: this is the test that the relay holds
/// opening datagrams rather than dropping them. (The shed-oldest rule itself is
/// covered by `relay::tests::an_id_over_its_allowance_sheds_its_oldest_datagram`,
/// because with a per-id allowance that covers a real stream this transfer is
/// nowhere near the limit.)
#[tokio::test]
async fn a_transfer_completes_through_the_proxy() {
    let endpoint = protofish4::Endpoint::bind("127.0.0.1:0".parse().unwrap())
        .await
        .expect("bind sink");
    let sink_addr = endpoint.local_addr().expect("sink addr");
    tokio::spawn({
        let e = Arc::clone(&endpoint);
        async move {
            let _ = e.run().await;
        }
    });
    tokio::spawn({
        let e = Arc::clone(&endpoint);
        async move {
            let mut t = tokio::time::interval(Duration::from_millis(10));
            loop {
                t.tick().await;
                e.tick().await;
            }
        }
    });

    let proxy = spawn_proxy(Some(sink_addr)).await;

    let raw = protofish4::random_key();
    let request_id = protofish4::RequestId(uuid::Uuid::new_v4());
    let (_armed, mut streams) = endpoint
        .arm(
            request_id,
            protofish4::SessionKey::from_bytes(&raw).unwrap(),
            protofish4::ReceiverConfig::cache_worker(),
        )
        .await
        .expect("arm");

    let sent = frames(20);
    let send = tokio::spawn({
        let (proxy_addr, sent) = (proxy.addr.to_string(), sent.clone());
        async move {
            protofish4::send_all(
                vec![proxy_addr],
                request_id,
                protofish4::SessionKey::from_bytes(&raw).unwrap(),
                protofish4::SenderConfig::default(),
                sent,
            )
            .await
        }
    });

    let mut got = Vec::new();
    while let Some(frame) = streams.rel.recv().await {
        got.push(frame.payload);
    }

    send.await.expect("join").expect("send through the proxy");
    let outcome = streams.outcome.await.expect("outcome");
    assert!(
        matches!(outcome, protofish4::RelOutcome::Complete { .. }),
        "the reliable stream must complete, which it only can if the sink's \
         acks found their way back through the proxy: {outcome:?}"
    );
    assert_eq!(got, sent.iter().map(|(_, p)| p.clone()).collect::<Vec<_>>());
}

/// A datagram for a request id with no route is dropped, and the proxy asks
/// about it once rather than on every packet.
#[tokio::test]
async fn an_unroutable_id_is_asked_about_once() {
    let proxy = spawn_proxy(None).await;
    let tap = UdpSocket::bind("127.0.0.1:0").await.expect("bind tap");

    let raw = protofish4::random_key();
    let key = protofish4::SessionKey::from_bytes(&raw).unwrap();
    let id = protofish4::RequestId(uuid::Uuid::new_v4());
    let header = protofish4::proto::header::Header::new(
        protofish4::proto::frame::PacketKind::Keepalive,
        id,
        0,
    );
    let datagram = protofish4::proto::crypto::seal(
        &key,
        header,
        protofish4::proto::types::Direction::Send,
        &[0u8; 4],
    )
    .expect("seal");

    for _ in 0..5 {
        tap.send_to(&datagram, proxy.addr).await.expect("send");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    assert_eq!(
        proxy.lookups.load(std::sync::atomic::Ordering::Relaxed),
        1,
        "a spray of packets for one unroutable id must not become a Redis load test"
    );
}

/// A route lookup that never answers must end in a drop, not in an id that is
/// pending forever.
///
/// This is the shape of the production failure it exists for: the tap streams a
/// whole message, the proxy holds the opening datagrams and drops the rest while
/// a stuck registry read keeps the id unresolved, the sender still reports a
/// completed stream, and the listener hears nothing. Bounding the lookup turns
/// that into one log line and one counter.
#[tokio::test]
async fn a_lookup_that_never_answers_is_given_up_on_and_counted() {
    struct Hanging {
        lookups: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait]
    impl RouteSource for Hanging {
        async fn lookup(&self, _request_id: &uuid::Uuid) -> Option<String> {
            self.lookups
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            std::future::pending::<()>().await;
            None
        }
    }

    let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.expect("bind proxy"));
    let addr = socket.local_addr().expect("proxy addr");
    let lookups = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let routes = Arc::new(Hanging {
        lookups: Arc::clone(&lookups),
    });
    tokio::spawn(async move {
        let _ = run(
            socket,
            routes,
            RelayConfig {
                max_routes: 16,
                max_negative: 16,
                max_pending: 8192,
                max_pending_per_id: 1024,
                route_idle: Duration::from_secs(60),
                negative_ttl: Duration::from_secs(5),
                lookup_timeout: Duration::from_millis(100),
            },
        )
        .await;
    });

    let tap = UdpSocket::bind("127.0.0.1:0").await.expect("bind tap");
    let raw = protofish4::random_key();
    let key = protofish4::SessionKey::from_bytes(&raw).unwrap();
    let id = protofish4::RequestId(uuid::Uuid::new_v4());
    let header = protofish4::proto::header::Header::new(
        protofish4::proto::frame::PacketKind::Keepalive,
        id,
        0,
    );
    let datagram = protofish4::proto::crypto::seal(
        &key,
        header,
        protofish4::proto::types::Direction::Send,
        &[0u8; 4],
    )
    .expect("seal");

    for _ in 0..3 {
        tap.send_to(&datagram, addr).await.expect("send");
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;

    assert_eq!(
        lookups.load(std::sync::atomic::Ordering::Relaxed),
        1,
        "the id is asked about once and then remembered as unroutable, \
         even though the registry never answered"
    );

    let scrape = zako3_ae_proxy::metrics::gather();
    assert!(
        scrape.contains(r#"aeproxy_route_lookups_total{result="timeout"}"#),
        "a lookup that timed out must be visible in the scrape:\n{scrape}"
    );
}

/// Anything that is not a protofish4 datagram is dropped without the proxy
/// making a routing decision about it.
#[tokio::test]
async fn junk_is_dropped_without_a_lookup() {
    let proxy = spawn_proxy(Some("127.0.0.1:9".parse().unwrap())).await;
    let tap = UdpSocket::bind("127.0.0.1:0").await.expect("bind tap");

    tap.send_to(b"not protofish4", proxy.addr)
        .await
        .expect("send");
    tap.send_to(&[0u8; 40], proxy.addr).await.expect("send");
    tokio::time::sleep(Duration::from_millis(50)).await;

    assert_eq!(proxy.lookups.load(std::sync::atomic::Ordering::Relaxed), 0);
}

/// A transfer's whole opening burst has to survive the route lookup.
///
/// This is the production shape: a sender emits a track as fast as its window
/// allows while the registry read is still in flight. With the per-id allowance
/// at eight the relay shed everything past the first eight frames, the receiver
/// was left holding a fragment of the sentence, and the sender still reported a
/// complete stream — no NACK came back to recover the rest. Every frame must
/// arrive, in order, when the allowance covers the burst.
#[tokio::test]
async fn a_burst_that_arrives_during_the_lookup_is_held_whole() {
    let endpoint = protofish4::Endpoint::bind("127.0.0.1:0".parse().unwrap())
        .await
        .expect("bind sink");
    let sink_addr = endpoint.local_addr().expect("sink addr");
    tokio::spawn({
        let e = Arc::clone(&endpoint);
        async move {
            let _ = e.run().await;
        }
    });
    tokio::spawn({
        let e = Arc::clone(&endpoint);
        async move {
            let mut t = tokio::time::interval(Duration::from_millis(10));
            loop {
                t.tick().await;
                e.tick().await;
            }
        }
    });

    // The lookup outlives the burst, so every datagram is held rather than
    // forwarded on the datagram path.
    let proxy = spawn_proxy_with(Some(sink_addr), Duration::from_millis(250)).await;
    let drops_before = pending_per_id_drops();

    let raw = protofish4::random_key();
    let request_id = protofish4::RequestId(uuid::Uuid::new_v4());
    let (_armed, mut streams) = endpoint
        .arm(
            request_id,
            protofish4::SessionKey::from_bytes(&raw).unwrap(),
            protofish4::ReceiverConfig::cache_worker(),
        )
        .await
        .expect("arm");

    let sent = frames(200);
    let send = tokio::spawn({
        let (proxy_addr, sent) = (proxy.addr.to_string(), sent.clone());
        async move {
            protofish4::send_all(
                vec![proxy_addr],
                request_id,
                protofish4::SessionKey::from_bytes(&raw).unwrap(),
                protofish4::SenderConfig::default(),
                sent,
            )
            .await
        }
    });

    let mut got = Vec::new();
    while let Some(frame) = streams.rel.recv().await {
        got.push(frame.payload);
    }

    send.await.expect("join").expect("send through the proxy");
    let outcome = streams.outcome.await.expect("outcome");
    assert!(
        matches!(outcome, protofish4::RelOutcome::Complete { .. }),
        "the reliable stream must complete: {outcome:?}"
    );
    assert_eq!(
        got.len(),
        200,
        "a burst that lands during the lookup must not be shed; got {} of 200 frames",
        got.len()
    );
    assert_eq!(got, sent.iter().map(|(_, p)| p.clone()).collect::<Vec<_>>());
    assert_eq!(
        pending_per_id_drops(),
        drops_before,
        "the relay must not shed a single datagram of a burst it is holding for a \
         lookup: every shed frame is audio the listener never hears"
    );
}

/// The `pending_per_id` drop counter, read back out of the scrape so the test
/// asserts the relay's own accounting rather than the transfer's end state.
/// A shed frame can still arrive by NACK, which is exactly why the end state
/// alone would pass with the allowance too small.
fn pending_per_id_drops() -> u64 {
    let scrape = zako3_ae_proxy::metrics::gather();
    let prefix = r#"aeproxy_datagrams_dropped_total{reason="pending_per_id"}"#;
    scrape
        .lines()
        .find(|l| l.starts_with(prefix))
        .and_then(|l| l.rsplit(' ').next())
        .and_then(|v| v.parse().ok())
        // Absent means nothing has ever been shed: a prometheus counter is only
        // registered once it is first incremented. The series name is pinned by
        // `a_lookup_that_never_answers_is_given_up_on_and_counted`, which asserts
        // the same scrape carries the lookup counter.
        .unwrap_or(0)
}
