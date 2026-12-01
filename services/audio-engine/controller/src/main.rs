use std::net::SocketAddr;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use ae_protocol::{AeAdvertisement, AudioEngineRpcServer};
use jsonrpsee::server::Server;
use serenity::Client;
use serenity::all::GatewayIntents;
use songbird::SerenityInit;

use zako3_audio_engine_controller::{
    address::{HeuristicSelfAddressResolver, SelfAddressResolver},
    config::AppConfig,
    hq_registry::{HqRegistryClient, report_guilds_once, run_ae_heartbeat, run_guild_reporter},
    ready_waiter::create_ready_waiter,
    server::AeTransportHandler,
};

use zako3_audio_engine_core::engine::session::SessionConfig;
use zako3_audio_engine_core::engine::session_manager::SessionManager;
use zako3_audio_engine_infra::{
    RedisStateService, discord::SongbirdDiscordService, taphub::RealTapHubService,
};

use zako3_audio_probe::init_injection_from_env;
use zako3_taphub_transport_client::{TransportClient, load_certs};
use zako3_telemetry::TelemetryConfig;

#[tokio::main(flavor = "multi_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Armed from ZAKO_STALL_INJECT at startup rather than on the first frame.
    if let Some(spec) = init_injection_from_env() {
        tracing::warn!(spec = %spec, "synthetic stall injection armed at startup");
    }

    let config = AppConfig::load();

    println!("Starting zako3 audio engine...");

    let _ = rustls::crypto::ring::default_provider().install_default();

    let telem_config = TelemetryConfig {
        service_name: config.service_name.clone(),
        otlp_endpoint: config.otlp_endpoint.clone(),
        metrics_port: Some(config.metrics_port),
    };

    let telemetry = zako3_telemetry::init(telem_config).await?;

    let certs = load_certs(&config.taphub_transport_cert_file).unwrap_or_else(|_| vec![]);

    // Create shared lazy cell for taphub connection
    let taphub_cell: Arc<tokio::sync::Mutex<Option<Arc<TransportClient>>>> =
        Arc::new(tokio::sync::Mutex::new(None));

    // Keep the taphub transport usable for the life of the process.
    //
    // A pooled connection can stop answering application requests while the
    // transport still calls it alive: keepalives are exchanged, every request
    // times out, and protofish3's reconnect path never replaces the endpoint
    // underneath it. The recovery used to be deleting the pod, which also took
    // that pod's voice sessions down. The supervisor does the same rebuild one
    // layer up — a brand new client, with a fresh QUIC endpoint and fresh
    // pooled connections — so only the requests already in flight are lost.
    {
        let cell = taphub_cell.clone();
        let config = config.clone();
        let certs = certs.clone();
        tokio::spawn(async move {
            run_taphub_supervisor(cell, config, certs).await;
        });
    }

    let legacy_taphub: Arc<dyn zako3_audio_engine_core::service::taphub::TapHubService> =
        Arc::new(RealTapHubService::new_lazy(taphub_cell));

    // The v4 audio plane, when configured. It wraps the taphub service rather
    // than replacing it: HQ answers `Legacy` for any tap that has not been
    // migrated, and the request falls straight through to the path above.
    let taphub_service = match build_hq_audio(&config, Arc::clone(&legacy_taphub)).await {
        Ok(Some(svc)) => {
            tracing::info!(sink_id = %config.sink_id(), "v4 audio plane enabled");
            svc
        }
        Ok(None) => {
            tracing::info!("AUDIO_PLANE_V4 off; using the taphub path only");
            legacy_taphub
        }
        Err(e) => {
            // Falling back rather than failing to start: a broken v4 setup must
            // not take audio down when the legacy path is right there.
            tracing::error!(%e, "failed to start the v4 audio plane; using taphub only");
            legacy_taphub
        }
    };

    // Step 1: Resolve advertised address.
    let advertised_addr = if let Some(addr) = &config.ae_advertise_addr {
        // Use explicit override if provided
        addr.clone()
    } else {
        // Otherwise, use heuristic resolution
        let address_resolver = HeuristicSelfAddressResolver::new(config.ae_port);
        match address_resolver.resolve() {
            Ok(addr) => addr,
            Err(e) => {
                tracing::error!(
                    "Failed to resolve advertised address: {}. \
                     Set AE_ADVERTISE_ADDR=host:port to override.",
                    e
                );
                std::process::exit(1);
            }
        }
    };

    tracing::info!("Advertised address: {}", advertised_addr);

    // Step 2: Create OnceLock for session_manager (will be filled later).
    let sm_cell: Arc<OnceLock<Arc<SessionManager>>> = Arc::new(OnceLock::new());

    // Step 3: Start the jsonrpsee HTTP server HQ dispatches commands to.
    let ae_listen_addr: SocketAddr = format!("0.0.0.0:{}", config.ae_port)
        .parse()
        .expect("Invalid AE listen address");

    let handler = AeTransportHandler::new(sm_cell.clone());
    let server = Server::builder()
        .build(ae_listen_addr)
        .await
        .expect("Failed to bind AE HTTP server");

    tracing::info!("AE HTTP server listening on {}", ae_listen_addr);

    let server_handle = server.start(handler.into_rpc());

    // Step 4: Resolve the Discord token this engine logs in as.
    //
    // No broker hands this out any more: it comes from this pod's own
    // environment. It has to be the same token this ordinal used before, since
    // the Redis session store is namespaced by it — a different token would
    // silently orphan every session this engine was supposed to rejoin.
    let token_str = match config.resolve_discord_token() {
        Some(token) => token,
        None => {
            tracing::error!(
                ordinal = ?config.pod_ordinal(),
                "no Discord token available; set DISCORD_TOKEN (single engine) or \
                 DISCORD_TOKENS (comma-separated pool indexed by pod ordinal)"
            );
            std::process::exit(1);
        }
    };

    // Step 5: Build the Discord / audio infrastructure with that token.
    let songbird_manager = songbird::Songbird::serenity();
    let (ready_waiter, mut ready_recv, mut ctx_recv) = create_ready_waiter();

    let intents = GatewayIntents::GUILD_VOICE_STATES | GatewayIntents::GUILDS;
    let mut discord_client = Client::builder(&token_str, intents)
        .event_handler_arc(ready_waiter)
        .register_songbird_with(songbird_manager.clone())
        .await
        .expect("Failed to create Discord client");

    tokio::spawn(async move {
        if let Err(e) = discord_client.start().await {
            tracing::error!("Discord client ended: {:?}", e);
        } else {
            tracing::warn!("Discord client exited without error");
        }
        tracing::error!("Discord task terminated, shutting down AE process for restart");
        std::process::exit(1);
    });

    ready_recv.recv().await;
    let serenity_ctx = ctx_recv
        .recv()
        .await
        .expect("ctx channel closed before ready");

    // Channel carrying terminal voice disconnects from the songbird driver-event watcher
    // (registered per-join) to the controller's consumer task below.
    let (disconnect_tx, mut disconnect_rx) = tokio::sync::mpsc::unbounded_channel::<(
        zako3_audio_engine_core::types::GuildId,
        zako3_audio_engine_core::types::ChannelId,
    )>();

    let discord_service = Arc::new(SongbirdDiscordService::new(
        songbird_manager.clone(),
        serenity_ctx.cache.clone(),
        disconnect_tx,
    ));

    // Redis-backed session store, namespaced by this bot's token so a restart rejoins exactly
    // this bot's previously-active channels. Best-effort: degrades to no persistence if Redis
    // is unavailable.
    let state_service = Arc::new(RedisStateService::new(&config.redis_url, &token_str).await);

    let session_manager = Arc::new(
        SessionManager::new(discord_service, state_service, taphub_service).with_session_config(
            SessionConfig {
                track_watchdog: Duration::from_secs(config.track_watchdog_secs),
                queue_max_age: Duration::from_secs(config.queue_max_age_secs),
            },
        ),
    );

    // Both limits are read once, here, so this line is the only in-cluster
    // record of what a running pod actually uses: the value can come from a
    // chart value, a `--set`, or the process environment, and the pod spec is
    // not always what a reader assumes it is.
    tracing::info!(
        track_watchdog_secs = config.track_watchdog_secs,
        queue_max_age_secs = config.queue_max_age_secs,
        // The cost a lost datagram adds to the queue is this number, so it
        // belongs in the same line as the other limits: it is the first thing
        // to check when "지연" is reported.
        jitter_stall_ms = zako3_opus_jitter::JitterConfig::from_env()
            .stall_timeout
            .as_millis() as u64,
        "Audio engine session limits configured"
    );

    // Fill the OnceLock now that session_manager is constructed
    let _ = sm_cell.set(session_manager.clone());

    // Rejoin any sessions persisted from a previous run. The bot reconnects to its channels
    // automatically; TL's reconcile will re-adopt these live sessions into its cache.
    match session_manager.list_sessions().await {
        Ok(persisted) if !persisted.is_empty() => {
            tracing::info!(
                count = persisted.len(),
                "Rejoining persisted voice sessions"
            );
            for s in persisted {
                if let Err(e) = session_manager.rejoin(&s).await {
                    tracing::error!(
                        guild_id = %s.guild_id,
                        channel_id = %s.channel_id,
                        "rejoin failed; dropping persisted session: {e}"
                    );
                    let _ = session_manager
                        .cleanup_session(s.guild_id, s.channel_id)
                        .await;
                }
            }
        }
        Ok(_) => {}
        Err(e) => tracing::warn!("failed to list persisted sessions for rejoin: {e}"),
    }

    // Consume terminal voice disconnects (songbird exhausted reconnects). Clean up the dead
    // session so TL's cache stays consistent and reconcile won't see it as dangling.
    {
        let sm = session_manager.clone();
        tokio::spawn(async move {
            while let Some((guild_id, channel_id)) = disconnect_rx.recv().await {
                tracing::warn!(
                    ?guild_id,
                    ?channel_id,
                    "terminal voice disconnect; cleaning up session"
                );
                if let Err(e) = sm.cleanup_session(guild_id, channel_id).await {
                    tracing::error!(
                        ?guild_id,
                        ?channel_id,
                        "driver-disconnect cleanup failed: {e}"
                    );
                }
            }
        });
    }

    // Step 6: announce ourselves to HQ and keep the registration alive.
    //
    // This happens after Discord is up because the advertisement carries the
    // bot's user id, which is only known once we are logged in — and HQ places
    // sessions by matching that id against Discord's voice state.
    let advertisement = AeAdvertisement {
        sink_id: config.sink_id(),
        client_id: serenity_ctx.cache.current_user().id.get().to_string(),
        advertise_addr: advertised_addr.clone(),
    };

    let registry = match HqRegistryClient::new(
        &config.hq_rpc_url,
        config.hq_rpc_admin_token.as_deref().unwrap_or_default(),
    ) {
        Ok(client) => client,
        Err(e) => {
            tracing::error!(
                hq_rpc_url = %config.hq_rpc_url,
                "failed to build the HQ registry client: {e}"
            );
            std::process::exit(1);
        }
    };

    loop {
        match registry.register(advertisement.clone()).await {
            Ok(()) => {
                tracing::info!(
                    hq_rpc_url = %config.hq_rpc_url,
                    sink_id = %advertisement.sink_id,
                    client_id = %advertisement.client_id,
                    "registered with HQ"
                );
                break;
            }
            Err(e) => {
                tracing::warn!("failed to register with HQ: {e}, retrying in 2s");
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }
    }

    tokio::spawn(run_ae_heartbeat(registry.clone(), advertisement.clone()));
    tokio::spawn(run_guild_reporter(
        serenity_ctx.clone(),
        registry.clone(),
        advertisement.client_id.clone(),
    ));
    report_guilds_once(&serenity_ctx, &registry, &advertisement.client_id).await;

    tracing::info!("Audio Engine is ready and connected to Discord!");
    telemetry.healthy();
    tracing::info!("Audio Engine is serving requests");

    // Step 7: Wait for server to stop OR shutdown signal
    #[cfg(unix)]
    {
        let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to register SIGTERM handler");
        tokio::select! {
            _ = server_handle.stopped() => {
                tracing::error!("AE HTTP server stopped unexpectedly");
                std::process::exit(1);
            }
            _ = tokio::signal::ctrl_c() => {
                tracing::info!("Received SIGINT, shutting down Audio Engine");
            }
            _ = sigterm.recv() => {
                tracing::info!("Received SIGTERM, shutting down Audio Engine");
            }
        }
    }
    #[cfg(not(unix))]
    {
        tokio::select! {
            _ = server_handle.stopped() => {
                tracing::error!("AE HTTP server stopped unexpectedly");
                std::process::exit(1);
            }
            _ = tokio::signal::ctrl_c() => {
                tracing::info!("Received ctrl+c, shutting down Audio Engine");
            }
        }
    }

    Ok(())
}

/// Build the v4 audio plane, or `None` when it is switched off.
///
/// Binds the UDP socket, starts advertising this engine as a sink, and returns
/// a service that falls back to `legacy` for any tap HQ has not migrated.
async fn build_hq_audio(
    config: &AppConfig,
    legacy: Arc<dyn zako3_audio_engine_core::service::taphub::TapHubService>,
) -> anyhow::Result<Option<Arc<dyn zako3_audio_engine_core::service::taphub::TapHubService>>> {
    if !config.audio_plane_v4 {
        return Ok(None);
    }
    let hq_url = config.hq_rpc_url.clone();

    let hq = zako3_audio_engine_infra::hq_client::HqAudioClient::new(
        &hq_url,
        config.hq_rpc_admin_token.as_deref().unwrap_or_default(),
        Duration::from_millis(config.hq_request_timeout_ms),
    )?;

    let bind: std::net::SocketAddr = config.udp_bind_addr.parse()?;
    let endpoint = protofish4::Endpoint::bind(bind).await?;
    tracing::info!(addr = %endpoint.local_addr()?, "protofish4 ingest listening");

    // One reader for the socket, plus a ticker driving per-transfer timers —
    // NACK retries and stall detection both hang off that.
    //
    // Supervised rather than fire-and-forget: `run` returns only when the
    // socket itself fails, and a process that keeps advertising the sink after
    // that receives no audio for any tap while looking perfectly healthy from
    // outside. Nothing else in the engine watches this task.
    tokio::spawn({
        let e = Arc::clone(&endpoint);
        async move {
            let restarts = opentelemetry::global::meter("zako3-audio-engine")
                .u64_counter("protofish4_endpoint_restarts_total")
                .with_description("Times the protofish4 ingest loop stopped and was restarted")
                .build();
            let mut backoff = Duration::from_millis(100);
            loop {
                let started = tokio::time::Instant::now();
                match Arc::clone(&e).run().await {
                    Ok(()) => tracing::warn!("protofish4 endpoint stopped; restarting"),
                    Err(err) => tracing::error!(%err, "protofish4 endpoint stopped; restarting"),
                }
                restarts.add(1, &[]);
                // A loop that ran for a while before failing is a new fault,
                // not a hot spin; reset the backoff so the restart is prompt.
                if started.elapsed() > Duration::from_secs(60) {
                    backoff = Duration::from_millis(100);
                }
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(30));
            }
        }
    });
    tokio::spawn({
        let e = Arc::clone(&endpoint);
        async move {
            let mut ticker = tokio::time::interval(Duration::from_millis(10));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                ticker.tick().await;
                e.tick().await;
            }
        }
    });

    let cache = Arc::new(zako3_cache_client::RemoteAudioCache::new(
        config.cache_rpc_url.clone(),
        config.cache_rpc_admin_token.clone(),
    )?);

    // Advertise where taps should send. `public_addr` stays unset while the
    // shared proxy owns the only public IP; setting it later moves taps
    // straight here with no protocol change.
    let registry = zako3_states::SinkRegistry::new(Arc::new(
        zako3_states::RedisCacheRepository::new(&config.redis_url).await?,
    ));
    zako3_audio_engine_infra::hq_audio::spawn_sink_heartbeat(
        registry,
        zako3_states::SinkAdvertisement {
            sink_id: config.sink_id(),
            kind: zako3_states::SinkKind::AudioEngine,
            internal_addr: config.udp_internal_addr(),
            public_addr: config.udp_public_addr.clone(),
        },
    );

    Ok(Some(Arc::new(
        zako3_audio_engine_infra::hq_audio::HqAudioService::new(
            hq,
            endpoint,
            cache,
            config.sink_id(),
            legacy,
        ),
    )))
}

/// Requests that may fail outright in a row before the taphub client is
/// replaced. Two attempts of 6s each make this roughly half a minute of
/// uninterrupted failure, which no transient in the logs has produced.
const TAPHUB_REBUILD_AFTER_FAILURES: u64 = 3;
/// How often the supervisor looks at the client's health.
const TAPHUB_HEALTH_INTERVAL: Duration = Duration::from_secs(10);
/// Floor on how often the client may be replaced. A taphub outage would
/// otherwise turn every health check into another connect attempt.
const TAPHUB_REBUILD_MIN_GAP: Duration = Duration::from_secs(60);

/// Builds one taphub client, with the stall report's upstream reader attached.
async fn connect_taphub(
    config: &AppConfig,
    certs: &[rustls::pki_types::CertificateDer<'static>],
) -> Result<TransportClient, String> {
    let client = TransportClient::connect(
        "0.0.0.0:0".parse().unwrap(),
        &config.taphub_url,
        config.taphub_sni.clone(),
        certs.to_vec(),
        Duration::from_millis(config.taphub_request_timeout_ms),
    )
    .await?;

    // Let a stall report carry taphub's two hops as well as the engine's own:
    // the reader is best-effort and a missing Redis only costs the report its
    // upstream half.
    Ok(
        client.with_upstream_hops(zako3_audio_engine_infra::RedisUpstreamHops::new(
            &config.redis_url,
        )),
    )
}

/// Owns the taphub client for the life of the process: connects it, watches
/// its exchange health, and replaces it when it stops answering.
///
/// Replacing is the same recovery an operator performs by deleting the pod,
/// scoped to the client: the new one binds its own QUIC endpoint, so it does
/// not inherit whatever state the old endpoint was stuck in.
async fn run_taphub_supervisor(
    cell: Arc<tokio::sync::Mutex<Option<Arc<TransportClient>>>>,
    config: AppConfig,
    certs: Vec<rustls::pki_types::CertificateDer<'static>>,
) {
    let mut last_rebuild: Option<std::time::Instant> = None;

    loop {
        let current = cell.lock().await.clone();

        match current {
            None => match connect_taphub(&config, &certs).await {
                Ok(t) => {
                    tracing::info!("Connected to taphub");
                    *cell.lock().await = Some(Arc::new(t));
                }
                Err(e) => {
                    tracing::warn!(error = %e, "Taphub connect failed; retrying in 5s");
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    continue;
                }
            },
            Some(client) => {
                let health = client.health();
                let cooling = last_rebuild.is_some_and(|at| at.elapsed() < TAPHUB_REBUILD_MIN_GAP);

                if health.is_wedged(TAPHUB_REBUILD_AFTER_FAILURES) && !cooling {
                    // Build the replacement before dropping the old client: a
                    // rebuild that cannot reach taphub leaves the engine on the
                    // client it already has rather than on nothing.
                    match connect_taphub(&config, &certs).await {
                        Ok(t) => {
                            tracing::warn!(
                                event = "taphub_client_rebuild",
                                consecutive_failures = health.consecutive_failures,
                                since_last_success_ms =
                                    health.since_last_success.map(|d| d.as_millis() as u64),
                                resets = health.resets,
                                "taphub transport stopped answering; replaced the client"
                            );
                            *cell.lock().await = Some(Arc::new(t));
                            last_rebuild = Some(std::time::Instant::now());
                        }
                        Err(e) => {
                            tracing::warn!(
                                error = %e,
                                "taphub client rebuild failed; keeping the current client"
                            );
                            last_rebuild = Some(std::time::Instant::now());
                            tokio::time::sleep(Duration::from_secs(5)).await;
                            continue;
                        }
                    }
                }
            }
        }

        tokio::time::sleep(TAPHUB_HEALTH_INTERVAL).await;
    }
}
