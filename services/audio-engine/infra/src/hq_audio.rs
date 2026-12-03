//! Serving audio through HQ's gateway instead of taphub.
//!
//! Implements the same [`TapHubService`] the engine already calls, so the
//! decoder, mixer and songbird path are untouched — the only thing that changes
//! is where the frames come from.
//!
//! The ordering that matters: the receiver is armed **before** HQ is called.
//! HQ may reach the tap and the tap may start sending while the RPC is still in
//! flight, so anything else would need a handshake to close the gap.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use protofish4::{BufferFeedback, Endpoint, ReceiverConfig, RelOutcome, SessionKey};
use tokio::sync::mpsc;
use zako3_audio_engine_audio::metrics;
use zako3_audio_engine_core::error::{ZakoError, ZakoResult};
use zako3_audio_engine_core::service::taphub::TapHubService;
use zako3_audio_engine_core::types::{
    AudioMetaResponse, AudioRequest, AudioResponse, CachedAudioRequest,
};
use zako3_cache_client::RemoteAudioCache;
use zako3_opus_jitter::{JitterConfig, OpusJitterBuffer, TimedFrame};
use zako3_types::TapHubError;
use zako3_types::cache::AudioCacheItem;
use zako3_types::hq::audio_dispatch::{
    AudioDispatch, MetaDispatch, SinkTicket, StreamOutcomeReport, StreamReport,
};

use crate::cache_tee::CacheTeeFactory;
use crate::hq_client::HqAudioClient;

/// PCM frames buffered towards the mixer.
const PCM_QUEUE: usize = 100;

/// Frames buffered between the UDP receiver and the jitter buffer.
///
/// This is burst slack, not playback latency: the jitter buffer stops pulling
/// once it is `max_lead_ms` ahead of the play head, so a deeper queue never puts
/// more audio in front of the listener than a shallow one did — it only decides
/// whether a sender that arrives in bursts loses frames.
///
/// The arithmetic it has to beat. A tap pauses above 10 s of reported occupancy
/// (`SenderConfig::buffer_high_water_ms`) but learns that from one of the
/// endpoint's acknowledgements, which go out every 200 ms
/// (`ReceiverConfig::ack_interval`). In that window a tap that is not paced to
/// realtime can deliver `max_outstanding` — 512 frames — per acknowledgement,
/// i.e. far above realtime, so a second or two of extra audio before the pause
/// lands is normal. The transport's own channel holds 256 frames and *discards*
/// (`try_send`, never blocking) whatever arrives while it is full. At 256 the
/// whole pipeline held 10.24 s — less than the point at which the tap is asked
/// to stop — so every burst overshot straight into a drop. On 2026-09-29 a
/// one-hour YouTube track lost ~13 % of its frames that way, ~1.5 s every 10 s,
/// which the listener hears as constant stutter.
const INGEST_QUEUE: usize = 1024;

/// The receiver bounds this engine asks for.
///
/// [`ReceiverConfig::audio_engine`] except for the reliable lane's stall
/// budget. That lane feeds the cache copy, and nobody is waiting on it, but the
/// first frame of a cold track can take far longer than five seconds — on
/// 2026-09-29 a YouTube tap that had to fetch metadata and then download before
/// it could encode anything produced nothing for 14.8 s, and the default
/// five-second budget aborted the copy before its first frame. The entry was
/// then never committed, so every play re-streamed the whole track live and no
/// second play ever got cheaper.
fn receiver_config() -> ReceiverConfig {
    ReceiverConfig {
        rel_stall_timeout: Duration::from_secs(30),
        ..ReceiverConfig::audio_engine()
    }
}

/// How long the endpoint may stay armed with not one audio frame arriving
/// before the transfer is abandoned.
///
/// Without it a tap that answered `AudioRequestSuccess` and then produced
/// nothing looked like a transfer in progress: playback sat on an empty stream
/// until the engine's 60s track watchdog fired, and the listener heard silence
/// with no error anywhere. This bound turns that into a failure HQ can route
/// elsewhere. 8s is ~10x supertonic's slowest measured synthesis (753ms) and
/// ~4x its slowest replica (2.1s on dc2-s1), so only a genuinely dead tap
/// trips it.
const FIRST_FRAME_DEADLINE: Duration = Duration::from_secs(8);

/// Sleep until `ts_ms` of the track has actually elapsed.
///
/// Reading a cache entry is not a clock: the server serves frames as fast as it
/// can, and handing all of them to the jitter buffer at once asks it to hold a
/// whole track it can never play — which is what made a long cache hit collapse
/// into its first fifteen seconds. Frames that are already due (a slow server,
/// or a stream being tailed while it is still being written) are not delayed.
async fn pace_to(started: tokio::time::Instant, ts_ms: u64) {
    let due = started + Duration::from_millis(ts_ms);
    if tokio::time::Instant::now() < due {
        tokio::time::sleep_until(due).await;
    }
}

/// Where playback has reached, reported back so the sender can pace itself.
///
/// The engine cannot measure how far ahead a sender has run: the frames it
/// would have to count are spread across queues it does not own — this
/// pipeline's ingest channel as much as the endpoint's own — so a number
/// computed here would top out at this pipeline's depth and never reach the
/// sender's water marks. It reports the one thing only it knows, the timestamp
/// playback has reached, and the endpoint subtracts that from the newest frame
/// it has received.
///
/// Without a sender to tell — the cache path, which has no tap attached — this
/// is inert.
#[derive(Clone, Default)]
struct Occupancy {
    feedback: Option<BufferFeedback>,
}

impl Occupancy {
    /// A report for a stream whose frames come from a tap.
    fn for_sender(feedback: BufferFeedback) -> Self {
        Self { feedback: Some(feedback) }
    }

    /// Playback reached this timestamp.
    fn note_playhead(&self, ts_ms: Option<u64>) {
        if let (Some(feedback), Some(ts_ms)) = (&self.feedback, ts_ms) {
            feedback.set_playhead_ms(ts_ms);
        }
    }
}

pub struct HqAudioService {
    hq: Arc<HqAudioClient>,
    endpoint: Arc<Endpoint>,
    tee: CacheTeeFactory,
    cache: Arc<RemoteAudioCache>,
    /// This engine's id, as advertised in the sink registry. HQ resolves it to
    /// an address when filling `deliver_to`.
    sink_id: String,
    /// Where the engine falls back for taps that have not been migrated.
    legacy: Arc<dyn TapHubService>,
}

impl HqAudioService {
    pub fn new(
        hq: Arc<HqAudioClient>,
        endpoint: Arc<Endpoint>,
        cache: Arc<RemoteAudioCache>,
        sink_id: String,
        legacy: Arc<dyn TapHubService>,
    ) -> Self {
        Self {
            hq,
            endpoint,
            tee: CacheTeeFactory::new(Arc::clone(&cache)),
            cache,
            sink_id,
            legacy,
        }
    }

    /// Tees that ended without committing, for the metrics endpoint.
    pub fn cache_tee_aborts(&self) -> u64 {
        self.tee.aborted_count()
    }

    /// Play an already-cached entry, straight from the cache server over HTTP.
    ///
    /// No tap and no UDP: this is the reliable path, and it is what makes a
    /// second play of the same track cost nothing.
    async fn play_from_cache(
        &self,
        meta: AudioMetaResponse,
        item: AudioCacheItem,
    ) -> ZakoResult<AudioResponse> {
        use zako3_preload_cache::{AudioCache, NextFrame};

        let mut reader = self
            .cache
            .open_reader(&item.tap_id, &item.key)
            .await
            .ok_or_else(|| {
                ZakoError::TapHub(TapHubError::Internal(
                    "HQ reported a cache hit but the entry could not be opened".to_string(),
                ))
            })?;

        let (frame_tx, frame_rx) = mpsc::channel(INGEST_QUEUE);
        tokio::spawn(async move {
            // Frames come out in order, so timestamps follow the frame index.
            let mut index = 0u64;
            // Playback starts here, so the timestamps can be paced against the
            // wall clock from the first frame on.
            let started = tokio::time::Instant::now();
            loop {
                match reader.next_frame().await {
                    Ok(NextFrame::Frame(bytes)) => {
                        let ts_ms = index * zako3_opus_jitter::FRAME_MS;
                        index += 1;
                        if frame_tx
                            .send(TimedFrame { ts_ms, payload: bytes.to_vec() })
                            .await
                            .is_err()
                        {
                            return;
                        }
                        pace_to(started, ts_ms).await;
                    }
                    Ok(NextFrame::Pending) => continue,
                    Ok(NextFrame::Done) => return,
                    Err(e) => {
                        tracing::warn!(%e, "cache read failed mid-stream");
                        return;
                    }
                }
            }
        });

        Ok(AudioResponse {
            cache_key: Some(meta.cache_key),
            metadatas: meta.metadatas,
            // No tap is attached to a cache read, so there is no sender to
            // report occupancy to.
            stream: self.spawn_decoder(frame_rx, None, Occupancy::default()),
        })
    }

    /// Decode frames into PCM for the mixer.
    ///
    /// The cache tee, when there is one, is fed from the reliable side rather
    /// than from here — playback and caching share a source but never a
    /// deadline.
    fn spawn_decoder(
        &self,
        frames: mpsc::Receiver<TimedFrame>,
        request_id: Option<uuid::Uuid>,
        occupancy: Occupancy,
    ) -> mpsc::Receiver<Vec<f32>> {
        let (pcm_tx, pcm_rx) = mpsc::channel(PCM_QUEUE);
        let hq = Arc::clone(&self.hq);

        tokio::spawn(async move {
            let mut jitter = match OpusJitterBuffer::new(frames, JitterConfig::from_env()) {
                Ok(j) => j,
                Err(e) => {
                    tracing::error!(%e, "failed to create the jitter buffer");
                    return;
                }
            };

            // Drops are counted as they happen, so report the delta rather
            // than waiting for the stream to end to mention them.
            let mut reported_drops = 0u64;

            loop {
                match jitter.yield_pcm().await {
                    Ok(Some(pcm)) => {
                        // Tell the sender how far behind playback is running.
                        // A tap that reports a full buffer pauses itself, which
                        // is what keeps the buffer from having to drop at all.
                        occupancy.note_playhead(jitter.playhead_ms());
                        let dropped = jitter.dropped_frames();
                        if dropped > reported_drops {
                            metrics::record_jitter_dropped(dropped - reported_drops);
                            reported_drops = dropped;
                        }
                        if pcm_tx.send(pcm).await.is_err() {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        tracing::error!(%e, "jitter buffer error");
                        break;
                    }
                }
            }

            if jitter.dropped_frames() > 0 {
                // A sender outrunning playback, rather than a network problem.
                tracing::warn!(
                    dropped = jitter.dropped_frames(),
                    ?request_id,
                    "frames dropped: the sender is running ahead of playback"
                );
            }
            let _ = hq;
        });

        pcm_rx
    }
}

#[async_trait]
impl TapHubService for HqAudioService {
    async fn request_audio(&self, request: CachedAudioRequest) -> ZakoResult<AudioResponse> {
        // Armed first, and held until the transfer is set up: the guard
        // disarms on drop, so an error anywhere below cannot leak a slot.
        let raw_key = protofish4::random_key();
        let ticket = SinkTicket {
            request_id: uuid::Uuid::new_v4(),
            encryption_key: raw_key,
        };
        let key = SessionKey::from_bytes(&raw_key)
            .map_err(|e| ZakoError::TapHub(TapHubError::Internal(e.to_string())))?;

        let (armed, streams) = self
            .endpoint
            .arm(
                protofish4::RequestId(ticket.request_id),
                key,
                receiver_config(),
            )
            .await
            .map_err(|e| ZakoError::TapHub(TapHubError::Internal(e.to_string())))?;

        // The interval that matters: from the sink being armed to the first
        // frame the tap actually sent. HQ cannot measure it — it never sees the
        // audio — so this is the only witness to how long the listener waited
        // before hearing anything, and the only way a tap that is slow without
        // ever failing becomes visible.
        let armed_at = tokio::time::Instant::now();

        let dispatch = self
            .hq
            .request_audio(&self.sink_id, ticket.clone(), request.clone())
            .await?;

        match dispatch {
            AudioDispatch::Legacy => {
                drop(armed);
                self.legacy.request_audio(request).await
            }
            AudioDispatch::CacheHit { meta, item } => {
                drop(armed);
                self.play_from_cache(meta, item).await
            }
            AudioDispatch::Dispatched { meta, cache_item } => {
                let tee = self.tee.open(
                    cache_item,
                    meta.metadatas.clone(),
                    meta.cache_key.clone(),
                );

                let (frame_tx, frame_rx) = mpsc::channel(INGEST_QUEUE);
                let mut streams = streams;
                let occupancy = Occupancy::for_sender(streams.feedback.clone());
                let request_id = ticket.request_id;
                let tap_id = request.tap_id.clone();
                let hq = Arc::clone(&self.hq);

                // Written once, by the playback task, and read by the reporting
                // task when the transfer ends. `None` there means no frame ever
                // arrived — not a slow tap, but a tap that produced nothing.
                let first_sample_ms: Arc<std::sync::Mutex<Option<u64>>> = Arc::default();
                let observed = Arc::clone(&first_sample_ms);

                // Playback: every frame that arrives, in arrival order.
                tokio::spawn(async move {
                    // Held for the life of the transfer; dropping it here would
                    // disarm the receiver mid-stream.
                    let _armed = armed;
                    while let Some(frame) = streams.unrel.recv().await {
                        if let Ok(mut slot) = observed.lock()
                            && slot.is_none()
                        {
                            *slot = Some(armed_at.elapsed().as_millis() as u64);
                        }
                        if frame_tx
                            .send(TimedFrame {
                                ts_ms: frame.ts.0,
                                payload: frame.payload,
                            })
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                });

                // Caching: the recovered copy, on its own task with no way to
                // signal back into playback.
                tokio::spawn(async move {
                    let mut received = 0u64;
                    while let Some(frame) = streams.rel.recv().await {
                        received += 1;
                        tee.offer(Bytes::from(frame.payload));
                    }

                    // What HQ hears from *this* end. The tap reports its own
                    // count over the WebSocket, and the two disagreeing is
                    // exactly the signal worth having — HQ sees neither the
                    // audio nor the loss otherwise.
                    let report = match streams.outcome.await {
                        Ok(RelOutcome::Complete { .. }) => {
                            tee.commit();
                            StreamReport::Completed { frames_sent: received }
                        }
                        Ok(RelOutcome::Aborted(reason)) => {
                            tracing::info!(?reason, %request_id, "cache copy abandoned");
                            // Dropping the tee aborts the upload, which is the
                            // safe default: an incomplete entry must never be
                            // committed.
                            StreamReport::Aborted {
                                frames_sent: received,
                                reason: format!("{reason:?}"),
                            }
                        }
                        Err(_) => StreamReport::Aborted {
                            frames_sent: received,
                            reason: "receiver closed before reporting".to_string(),
                        },
                    };
                    hq.report_stream_outcome(StreamOutcomeReport {
                        request_id,
                        tap_id,
                        time_to_first_sample_ms: first_sample_ms
                            .lock()
                            .ok()
                            .and_then(|slot| *slot),
                        report,
                    })
                    .await;
                });

                Ok(AudioResponse {
                    cache_key: Some(meta.cache_key),
                    metadatas: meta.metadatas,
                    stream: self.spawn_decoder(frame_rx, Some(request_id), occupancy),
                })
            }
        }
    }

    async fn preload_audio(&self, request: CachedAudioRequest) -> ZakoResult<AudioMetaResponse> {
        match self.hq.preload_audio(request.clone()).await? {
            MetaDispatch::Ready(meta) => Ok(meta),
            MetaDispatch::Legacy => self.legacy.preload_audio(request).await,
        }
    }

    async fn request_audio_meta(&self, request: AudioRequest) -> ZakoResult<AudioMetaResponse> {
        match self.hq.request_audio_meta(request.clone()).await? {
            MetaDispatch::Ready(meta) => Ok(meta),
            MetaDispatch::Legacy => self.legacy.request_audio_meta(request).await,
        }
    }
}

/// Advertise this engine's UDP address, so HQ can point taps at it.
///
/// Refreshed well inside the lease so two consecutive failures do not make a
/// healthy engine look gone.
pub fn spawn_sink_heartbeat(
    registry: zako3_states::SinkRegistry,
    ad: zako3_states::SinkAdvertisement,
) {
    let interval = Duration::from_secs((registry.lease_ttl_secs() / 3).max(1));
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            if let Err(e) = registry.advertise(&ad).await {
                tracing::warn!(%e, sink_id = %ad.sink_id, "failed to advertise this sink");
            }
        }
    });
}
