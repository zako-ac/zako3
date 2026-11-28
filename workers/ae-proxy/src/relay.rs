//! One socket, one loop, no key material.
//!
//! ## Why a single socket
//!
//! The tap's NAT keys its mapping on `(tap_source, proxy_destination)`. Replying
//! to it from a different socket — a per-sink ephemeral one, say — means a
//! symmetric NAT drops every sink→tap packet, which is to say every `Ack` and
//! every `Nack`, silently and only in production. So the proxy receives and
//! sends both directions on the one public socket, and demultiplexes by
//! `request_id` and source address instead.
//!
//! ## What it never does
//!
//! Never decrypts, never buffers payloads, never parses past the 22-byte
//! cleartext header. `Header::peek_request_id` tolerates packet kinds it does
//! not recognise, so new kinds can ship on the endpoints without redeploying
//! this.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use protofish4::proto::header::Header;
use tokio::net::{UdpSocket, lookup_host};
use tokio::sync::mpsc;

use crate::metrics;
use crate::table::{Decision, DropReason, RouteTable};

/// Where `request_id → sink` comes from. A trait so the relay is testable
/// without Redis.
#[async_trait]
pub trait RouteSource: Send + Sync + 'static {
    /// The sink's authority string, e.g. `"release-name-cache:4101"`.
    async fn lookup(&self, request_id: &uuid::Uuid) -> Option<String>;
}

#[async_trait]
impl RouteSource for zako3_states::SinkRegistry {
    async fn lookup(&self, request_id: &uuid::Uuid) -> Option<String> {
        self.lookup_route(request_id).await
    }
}

pub struct RelayConfig {
    pub max_routes: usize,
    pub max_negative: usize,
    /// Datagrams held across every in-flight route lookup, together.
    ///
    /// The first packets of a transfer arrive before the route is known, and a
    /// sender that opens with a burst can empty its whole send window into that
    /// window — leaving nothing to trigger the sink's first `Ack`, so the
    /// transfer dies of `NoAck` rather than losing a frame or two. Holding them
    /// for the length of one Redis read fixes that.
    ///
    /// One global budget rather than one per request id: the ids are
    /// attacker-chosen, so a per-id allowance multiplies straight into memory.
    pub max_pending: usize,
    /// Datagrams one request id may hold while its route resolves.
    ///
    /// The global budget bounds memory; this bounds *fairness*: without it a
    /// single id spraying while its lookup is in flight would fill the whole
    /// budget and deny every other transfer its opening window.
    ///
    /// It must be at least one transfer's opening burst. A sender streams its
    /// whole track as fast as its window allows and every datagram of it lands
    /// inside one Redis read; at 8 the relay shed about half of every TTS
    /// stream and the listener heard a fraction of each sentence (measured
    /// 2026-11-29: 5077 `pending_per_id` drops against 411 datagrams returned
    /// to the tap, so nothing was recovering them, and engine playback covered
    /// 42% of the audio HQ reported sending).
    pub max_pending_per_id: usize,
    pub route_idle: Duration,
    pub negative_ttl: Duration,
    /// How long one route lookup may run before it is given up on. See
    /// [`RelayConfig::max_pending`] for why the lookup is off the datagram
    /// path, and [`spawn_lookup`] for why it must still end.
    pub lookup_timeout: Duration,
}

struct Resolution {
    id: protofish4::RequestId,
    sink: Option<SocketAddr>,
}

/// Read datagrams until the socket fails.
pub async fn run(
    socket: Arc<UdpSocket>,
    routes: Arc<dyn RouteSource>,
    cfg: RelayConfig,
) -> anyhow::Result<()> {
    let mut table = RouteTable::new(
        cfg.max_routes,
        cfg.max_negative,
        cfg.route_idle,
        cfg.negative_ttl,
    );
    // Lookups run off the datagram path. Doing them inline would let a spray of
    // guessed request ids stall the relay behind Redis round-trips.
    let (resolved_tx, mut resolved_rx) = mpsc::channel::<Resolution>(1024);
    let mut pending: VecDeque<Pending> = VecDeque::new();
    let per_id_cap = per_id_allowance(cfg.max_pending, cfg.max_pending_per_id);
    let mut sweeper = tokio::time::interval(Duration::from_secs(10));
    sweeper.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut buf = vec![0u8; 2048];
    loop {
        tokio::select! {
            res = socket.recv_from(&mut buf) => {
                let (len, from) = res?;
                let now = Instant::now();
                let Ok(id) = Header::peek_request_id(&buf[..len]) else {
                    metrics::DROPPED.with_label_values(&["malformed"]).inc();
                    continue;
                };
                match table.route(id, from, now) {
                    Decision::ToSink(to) => forward(&socket, &buf[..len], to, "to_sink").await,
                    Decision::ToTap(to) => forward(&socket, &buf[..len], to, "to_tap").await,
                    Decision::Lookup => {
                        hold(
                            &mut pending,
                            cfg.max_pending,
                            per_id_cap,
                            id,
                            &buf[..len],
                            from,
                        );
                        spawn_lookup(
                            Arc::clone(&routes),
                            resolved_tx.clone(),
                            id,
                            cfg.lookup_timeout,
                        );
                    }
                    Decision::Pending => {
                        hold(
                            &mut pending,
                            cfg.max_pending,
                            per_id_cap,
                            id,
                            &buf[..len],
                            from,
                        );
                    }
                    Decision::Drop(reason) => {
                        metrics::DROPPED.with_label_values(&[label(reason)]).inc();
                    }
                }
            }
            Some(r) = resolved_rx.recv() => {
                let now = Instant::now();
                table.resolved(r.id, r.sink, now);
                // Replayed through `route` rather than sent straight on, so the
                // held datagrams do the address pinning in the order they
                // actually arrived.
                let mut held = Vec::new();
                pending.retain(|p| {
                    if p.id == r.id {
                        held.push((p.datagram.clone(), p.from));
                        false
                    } else {
                        true
                    }
                });
                let mut needs_lookup = false;
                for (datagram, from) in held {
                    match table.route(r.id, from, now) {
                        Decision::ToSink(to) => forward(&socket, &datagram, to, "to_sink").await,
                        Decision::ToTap(to) => forward(&socket, &datagram, to, "to_tap").await,
                        Decision::Drop(reason) => {
                            metrics::DROPPED.with_label_values(&[label(reason)]).inc();
                        }
                        // The table forgot this id again while its datagrams
                        // were in hand — the negative cache is full and evicts
                        // rather than growing. Leaving it alone would put the id
                        // back in the held-and-dropped state this whole change
                        // is about, so ask again.
                        Decision::Lookup => {
                            needs_lookup = true;
                            metrics::DROPPED.with_label_values(&["resolving"]).inc();
                        }
                        Decision::Pending => {
                            metrics::DROPPED.with_label_values(&["resolving"]).inc();
                        }
                    }
                }
                if needs_lookup {
                    spawn_lookup(
                        Arc::clone(&routes),
                        resolved_tx.clone(),
                        r.id,
                        cfg.lookup_timeout,
                    );
                }
                metrics::ROUTES.set(table.live_routes() as i64);
            }
            _ = sweeper.tick() => {
                let now = Instant::now();
                // Anything still held when its lookup has been swept has no
                // route coming, so it is only holding memory.
                let idle = cfg.route_idle;
                pending.retain(|p| now.duration_since(p.since) < idle);
                let swept = table.sweep(now);
                if swept.idle > 0 {
                    metrics::EVICTED.with_label_values(&["idle"]).inc_by(swept.idle as u64);
                }
                if swept.negative > 0 {
                    metrics::EVICTED
                        .with_label_values(&["negative_expired"])
                        .inc_by(swept.negative as u64);
                }
                metrics::ROUTES.set(table.live_routes() as i64);
            }
        }
    }
}

struct Pending {
    id: protofish4::RequestId,
    datagram: Vec<u8>,
    from: SocketAddr,
    since: Instant,
}

/// Datagrams one request id may hold while its route resolves — default for
/// [`RelayConfig::max_pending_per_id`].
///
/// The global budget bounds memory; this bounds *fairness*. Without it a single
/// id spraying while its lookup is in flight fills the whole budget and denies
/// every other transfer its opening window — and the ids are attacker-chosen,
/// so that is a cheap thing to do on purpose.
///
/// 8 was too small to serve its actual purpose. A TTS stream is 50–150
/// datagrams and the sender emits them as fast as its window allows, so almost
/// all of a stream arrived inside the one Redis read and the relay shed
/// everything past the first 8. The receiver then held a fragment: playback
/// ran at 42% of the audio HQ had sent, and no NACK was coming back to recover
/// the rest (411 datagrams returned to the tap against 5077 shed).
///
/// 1024 rather than 512 because protofish4's default sender window is 512
/// outstanding frames: a saturated window parked during a lookup holds exactly
/// 512 `Data`s and then the `End`, so an allowance of 512 would evict the first
/// frame on the one path the drop-oldest rule exists to protect.
pub const DEFAULT_MAX_PENDING_PER_ID: usize = 1024;

/// What one request id may really hold, given the global budget.
///
/// Clamped to a quarter of the global budget, so neither an operator nor a
/// chart that still carries the old 512 global can let a single id take
/// everything: a per-id allowance as large as the global one is no fairness at
/// all. The floor keeps a deliberately small global budget from making the
/// allowance useless.
fn per_id_allowance(cap: usize, requested: usize) -> usize {
    requested.min((cap / 4).max(8))
}

fn hold(
    pending: &mut VecDeque<Pending>,
    cap: usize,
    per_id_cap: usize,
    id: protofish4::RequestId,
    datagram: &[u8],
    from: SocketAddr,
) {
    if pending.len() >= cap {
        metrics::DROPPED.with_label_values(&["pending_full"]).inc();
        return;
    }
    // Over its allowance, an id drops its *oldest* held datagram rather than
    // refusing the new one. Which end gets dropped decides whether the transfer
    // survives: a missing `Data` is a gap the receiver NACKs back, but the
    // sender never retransmits `End`, so dropping the tail hangs the transfer
    // until its finalize timeout and fails it outright.
    if pending.iter().filter(|p| p.id == id).count() >= per_id_cap {
        if let Some(oldest) = pending.iter().position(|p| p.id == id) {
            pending.remove(oldest);
        }
        metrics::DROPPED
            .with_label_values(&["pending_per_id"])
            .inc();
    }
    pending.push_back(Pending {
        id,
        datagram: datagram.to_vec(),
        from,
        since: Instant::now(),
    });
}

async fn forward(socket: &UdpSocket, datagram: &[u8], to: SocketAddr, direction: &str) {
    if let Err(e) = socket.send_to(datagram, to).await {
        tracing::warn!(%e, %to, "failed to relay a datagram");
        metrics::DROPPED.with_label_values(&["send_failed"]).inc();
    } else {
        metrics::FORWARDED.with_label_values(&[direction]).inc();
    }
}

fn spawn_lookup(
    routes: Arc<dyn RouteSource>,
    tx: mpsc::Sender<Resolution>,
    id: protofish4::RequestId,
    timeout: Duration,
) {
    tokio::spawn(async move {
        // Everything the answer needs — the registry read and the address
        // resolution behind it — runs inside one budget. Unbounded, a single
        // stuck read would keep this id in `Pending` indefinitely: the relay
        // would hold the first handful of datagrams and drop every one after
        // them, the sender would still report a completed stream, and the
        // listener would hear nothing at all. That is the shape of an "audio
        // sometimes just does not arrive" incident, so it is made to end here.
        let resolved = tokio::time::timeout(timeout, async {
            let authority = routes.lookup(&id.0).await;
            // Resolved once, here, and never on the datagram path: the registry
            // stores authority strings, and a DNS round-trip per packet would be
            // a far worse cost than the Redis read it follows.
            match &authority {
                Some(a) => match lookup_host(a.as_str()).await {
                    Ok(mut addrs) => addrs.next(),
                    Err(e) => {
                        tracing::warn!(%e, %a, "could not resolve a sink address");
                        None
                    }
                },
                None => None,
            }
        })
        .await;

        let sink = match resolved {
            Ok(sink) => sink,
            Err(_) => {
                metrics::LOOKUPS.with_label_values(&["timeout"]).inc();
                tracing::warn!(
                    request_id = %id.0,
                    timeout_ms = timeout.as_millis() as u64,
                    "route lookup timed out; this request id is marked unroutable for the \
                     negative TTL and its datagrams are dropped, not held"
                );
                None
            }
        };

        // A miss and a timeout both end as `None`: what the relay needs is a
        // decision, and "no route" is one. Without it the id would stay in
        // `Pending` no matter how long the relay ran.
        if resolved.is_ok() {
            metrics::LOOKUPS
                .with_label_values(&[if sink.is_some() { "hit" } else { "miss" }])
                .inc();
        }
        let _ = tx.send(Resolution { id, sink }).await;
    });
}

fn label(reason: DropReason) -> &'static str {
    match reason {
        DropReason::NoRoute => "no_route",
        DropReason::NotAParty => "not_a_party",
        DropReason::NoTapYet => "no_tap_yet",
        DropReason::Full => "table_full",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(port: u16) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], port))
    }

    #[test]
    fn an_id_over_its_allowance_sheds_its_oldest_datagram() {
        let id = protofish4::RequestId(uuid::Uuid::new_v4());
        let mut pending: VecDeque<Pending> = VecDeque::new();
        for frame in 0..5u8 {
            hold(&mut pending, 100, 3, id, &[frame], addr(9000));
        }
        let kept: Vec<u8> = pending.iter().map(|p| p.datagram[0]).collect();
        assert_eq!(
            kept,
            vec![2, 3, 4],
            "the newest datagrams must survive: `End` is never retransmitted, so \
             shedding the tail hangs the transfer instead of leaving a NACKable gap"
        );
    }

    #[test]
    fn a_held_datagram_that_does_not_fit_the_global_budget_is_refused() {
        let id = protofish4::RequestId(uuid::Uuid::new_v4());
        let mut pending: VecDeque<Pending> = VecDeque::new();
        for frame in 0..3u8 {
            hold(&mut pending, 2, 100, id, &[frame], addr(9000));
        }
        let kept: Vec<u8> = pending.iter().map(|p| p.datagram[0]).collect();
        assert_eq!(kept, vec![0, 1], "the global cap is the harder limit");
    }

    #[test]
    fn one_id_cannot_take_more_than_a_quarter_of_the_global_budget() {
        assert_eq!(per_id_allowance(8192, 1024), 1024);
        assert_eq!(
            per_id_allowance(512, 1024),
            128,
            "a chart that still carries the old 512 global must not let one id \
             hold the whole budget"
        );
        assert_eq!(per_id_allowance(8, 1024), 8, "a tiny budget still works");
    }
}
