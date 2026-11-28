use std::sync::Arc;

use hq_core::service::playback::DroppedReason;
use hq_core::{CoreResult, Service};
use hq_types::{
    AudioRequestString, ChannelId, GuildId, QueueName,
    hq::{DiscordUserId, TapId},
};
use serenity::{
    all::{Context, EventHandler},
    async_trait,
};
use tracing::instrument;
use zako3_emoji_matcher_proto::EmojiScopeMatchRequest;

use crate::util::{VoiceStateExt, extract_custom_emojis};

pub struct MessageCreateHandler {
    pub service: Arc<Service>,
}

const FALLBACK_TAP_NAME: &str = "google";

#[async_trait]
impl EventHandler for MessageCreateHandler {
    #[instrument(
        name = "message_create", skip(self, ctx, msg),
        fields(
            guild_id = ?msg.guild_id.map(u64::from),
            channel_id = %msg.channel_id.to_string(),
            author_id = %msg.author.id.to_string(), 
            content = %msg.content,
            message_id = %msg.id.to_string(),
        )
    )]
    async fn message(&self, ctx: Context, msg: serenity::all::Message) {
        tracing::info!("Received message: {}", msg.content);

        if let Err(e) = handle_message_create(self.service.clone(), ctx, msg).await {
            tracing::warn!("Error handling message create: {}", e);
        }
    }
}

async fn handle_message_create(
    service: Arc<Service>,
    ctx: Context,
    msg: serenity::all::Message,
) -> CoreResult<()> {
    let guild_id = match msg.guild_id {
        Some(gid) => GuildId::from(gid.get()),
        None => return Ok(()),
    };

    if msg.author.bot {
        return Ok(());
    }

    let user_voice_info = msg.guild(&ctx.cache).and_then(|guild| {
        guild
            .voice_states
            .get(&msg.author.id)
            .map(|vs| vs.to_user_voice_info())
    });

    let message_channel_id = ChannelId::from(msg.channel_id.get());
    let author_id = DiscordUserId::from(msg.author.id.get().to_string());

    // Fire-and-forget: ask the emoji-matcher worker to scan this user's scopes
    // for any near-identical existing emoji rule and auto-add a mapping.
    if let Some(publisher) = service.emoji_match_publisher.as_ref() {
        let author_hq_id = service
            .tap
            .get_user_by_discord_id(&author_id.to_string())
            .await
            .ok()
            .flatten()
            .map(|u| u.id.0);
        for emoji in extract_custom_emojis(&msg.content) {
            publisher.notify(EmojiScopeMatchRequest {
                emoji_id: emoji.id,
                emoji_name: emoji.name,
                emoji_animated: emoji.animated,
                guild_id: guild_id.to_string(),
                user_id: author_hq_id.clone(),
            });
        }
    }

    if service.tts_channel.is_enabled(&message_channel_id).await? {
        let content = msg.content.trim();

        let user = service
            .tap
            .get_user_by_discord_id(&author_id.to_string())
            .await?;

        let user_id_optional = user.as_ref().map(|u| u.id.clone());

        let settings = service
            .user_settings
            .get_effective_settings(&user_id_optional, Some(&guild_id.to_string()))
            .await?;

        let tap_id = resolve_tap_id_for_user(&service, &settings).await?;

        let channel_ids = service
            .playback
            .resolve_tts_channels(
                guild_id,
                message_channel_id,
                user_voice_info.clone(),
                &settings,
            )
            .await?;

        let message_id = msg.id.to_string();

        if !channel_ids.is_empty() {
            let attach_count = msg.attachments.len();
            let with_attach = if attach_count > 0 {
                format!("첨부파일 {attach_count}개와 함께, {content}")
            } else {
                content.to_string()
            };

            let mapped: AudioRequestString = service
                .mapping
                .map_text(
                    with_attach.to_string(),
                    guild_id,
                    message_channel_id,
                    author_id.clone(),
                    settings.text_mappings,
                    settings.emoji_mappings,
                )
                .await?
                .trim()
                .to_string()
                .into();

            let queue_name = queue_name(&author_id, settings.enable_tts_queue);

            let mapped = mapped.to_string().trim().to_string();

            if !mapped.is_empty() {
                tracing::Span::current().record("tts_content", &mapped);
                tracing::Span::current().record("tts_channel_count", channel_ids.len());

                for channel_id in channel_ids {
                    // One channel failing must not drop the message for the
                    // others, and neither channel should abort the handler:
                    // `play_with_retry` has already retried once, logged the
                    // structured drop and counted it.
                    let _ = service
                        .playback
                        .play_with_retry(
                            guild_id,
                            channel_id,
                            queue_name.clone(),
                            tap_id.clone(),
                            mapped.to_owned().into(),
                            1.0.into(),
                            &author_id,
                            Some(&message_id),
                        )
                        .await;
                }
            } else {
                service.playback.record_dropped(
                    DroppedReason::MappingEmpty,
                    guild_id,
                    message_channel_id,
                    &author_id,
                    Some(&message_id),
                );
            }
        } else {
            // Nothing to play into. Which "nothing" this is decides whether the
            // loss is a setting or a fault: a session elsewhere in the guild
            // that the reading rule excluded is ordinary, while no session at
            // all means nobody in this guild could have heard the message.
            let sessions = service.playback.bot_voice_presence(guild_id).await;
            let reason = match sessions {
                // No presence source: cannot tell, so do not claim a loss.
                None => {
                    tracing::warn!(
                        guild_id = %guild_id,
                        "no voice-presence source; cannot tell whether this guild has a session"
                    );
                    DroppedReason::NotInChannel
                }
                Some(sessions) if sessions.is_empty() => {
                // The one line to read when a user says Zako ignored them: it
                // carries where the author was, what rule applied, and that the
                // guild had no session at all.
                tracing::info!(
                    guild_id = %guild_id,
                    channel_id = %message_channel_id,
                    user_id = %author_id,
                    message_id = %message_id,
                    author_voice_channel = ?user_voice_info
                        .as_ref()
                        .and_then(|v| v.channel_id)
                        .map(u64::from),
                    text_reading_rule = ?settings.text_reading_rule,
                    "no Zako session in this guild; the message has nowhere to be read"
                );
                    DroppedReason::NoBotSession
                }
                Some(_) => DroppedReason::NotInChannel,
            };
            service.playback.record_dropped(
                reason,
                guild_id,
                message_channel_id,
                &author_id,
                Some(&message_id),
            );
        }
    }

    Ok(())
}

fn queue_name(user_id: &DiscordUserId, queue_tts: bool) -> QueueName {
    if queue_tts {
        format!("tts_{}", user_id).into()
    } else {
        format!("temp-{}-{}", user_id, uuid::Uuid::new_v4()).into()
    }
}

async fn resolve_tap_id_for_user(
    service: &Service,
    settings: &hq_types::hq::UserSettings,
) -> CoreResult<TapId> {
    if let Some(tap_id) = &settings.tts_voice {
        return Ok(tap_id.clone());
    }
    // Fallback: resolve default tap by name
    if let Some(tap) = service
        .tap
        .get_tap_by_name(&hq_types::hq::TapName::from(FALLBACK_TAP_NAME.to_string()))
        .await?
    {
        return Ok(tap.id);
    }
    Err(hq_core::CoreError::NotFound(format!(
        "Default tap '{}' not found.",
        FALLBACK_TAP_NAME
    )))
}
