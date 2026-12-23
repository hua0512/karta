use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use kovi_onebot::MsgEvent;
use kovi_onebot::event::PostType;

use karta_core::cache::{cache_key, sweep_dirs};
use karta_core::config::Config;
use karta_core::message::{MessageOutput, MessageSegment, RenderOutput};
use karta_core::render::{PendingMedia, Rendered};
use karta_core::{ParserEngine, ParserError};
use karta_platforms::{CredentialManager, RefreshOutcome};

use crate::delivery::Delivery;
use crate::gate::{FlightOutcome, ParseGate};
use crate::input::extract_text_from_message;
use crate::rate_limit::UserRateLimit;
use crate::reaction::{REACTION_ACK, REACTION_FAILURE, REACTION_SUCCESS, try_react};
use crate::state::RuntimeState;

/// What limits the work messages can cause.
pub(crate) struct Limits {
    parses: ParseGate,
    /// Audio and video downloads take minutes. With a gate of their own they
    /// can't keep other messages from getting their card.
    media: ParseGate,
    users: UserRateLimit,
}

impl Limits {
    pub(crate) fn new(config: &Config) -> Self {
        Self {
            parses: ParseGate::new(config.max_concurrent_parses),
            media: ParseGate::new(config.max_concurrent_parses),
            users: UserRateLimit::new(config.user_parses_per_minute),
        }
    }
}

/// Process an incoming message event through moderation checks, single-flight
/// parsing/rendering, reply delivery, and status reactions.
pub(crate) async fn handle_message(
    event: &MsgEvent,
    engine: &ParserEngine,
    state: &RuntimeState,
    limits: &Limits,
) {
    let config = engine.config();

    // Ignore the bot's own messages. NapCat with message_sent
    // reporting delivers outgoing messages back as events; parsing
    // them (with append_url) would loop forever.
    if event.user_id == event.self_id || event.post_type == PostType::MessageSent {
        return;
    }

    // Cheap moderation checks before any matching or network work.
    if !config.access_control.allows(event.user_id, event.group_id)
        || state.is_user_banned(event.user_id)
    {
        return;
    }
    // Blacklist mode: on unless toggled off; whitelist mode: off
    // unless toggled on. Private chats are always enabled.
    if let Some(gid) = event.group_id
        && !state.is_group_enabled(gid, config.group_blacklist_enabled)
    {
        return;
    }

    // Extract text from message: try JSON card URLs first, then plain text.
    let Some(text) = extract_text_from_message(&event.message, event.borrow_text()) else {
        return;
    };

    // Resolve the platform up front so a disabled platform never
    // triggers the ack reaction or a wasted network parse.
    let Some((platform, link)) = engine.match_link(&text) else {
        return;
    };
    if let Some(gid) = event.group_id
        && state.is_platform_disabled_in_group(gid, platform)
    {
        tracing::debug!(
            platform = platform.slug(),
            group = gid,
            "Platform disabled in group, skipping"
        );
        return;
    }
    if !limits.users.admit(event.user_id) {
        tracing::debug!(user = event.user_id, "Over the per-minute limit, skipping");
        return;
    }

    react(event, config, REACTION_ACK).await;
    tracing::debug!(text = %text, "Processing message");

    let key = cache_key(&format!("{}|{link}", platform.slug()));
    let work = run_parse_render(engine, &text);
    let reply = match limits.parses.run(key.clone(), work).await {
        FlightOutcome::Rendered(reply) => reply,
        // Pattern pre-matched but the full parse found nothing.
        FlightOutcome::NoResult => return,
        FlightOutcome::Failed(error) => {
            // The leading flight already logged at warn; this ties the
            // shared failure back to each waiting message.
            tracing::debug!(%error, "Parse flight failed for this message");
            react(event, config, REACTION_FAILURE).await;
            return;
        }
    };

    let mut delivery = Delivery::default();
    if config.forward_all_messages {
        // One forward for everything has to wait for the slowest part.
        let mut outputs = reply.ready.clone();
        outputs.extend(fetch_media(limits, key, &reply.pending).await);
        delivery
            .send_as_one_forward(event, &outputs, config.need_upload)
            .await;
    } else {
        delivery
            .send_each(event, &reply.ready, config.need_upload)
            .await;
        let media = fetch_media(limits, key, &reply.pending).await;
        delivery.send_each(event, &media, config.need_upload).await;
    }

    if !delivery.delivered_any {
        tracing::warn!("No reply was delivered for a rendered result");
    }
    let reaction = if delivery.delivered_any && !delivery.incomplete {
        REACTION_SUCCESS
    } else {
        REACTION_FAILURE
    };
    react(event, config, reaction).await;
}

async fn react(event: &MsgEvent, config: &Config, emoji: &str) {
    if config.reaction_enabled {
        try_react(event, event.message_id, event.group_id, emoji).await;
    }
}

/// Fetch the audio and video of a reply, once for all messages waiting on it.
async fn fetch_media(limits: &Limits, key: String, pending: &PendingMedia) -> Vec<RenderOutput> {
    if pending.is_empty() {
        return Vec::new();
    }
    let work = async { rendered(pending.resolve().await) };
    match limits.media.run(key, work).await {
        FlightOutcome::Rendered(media) => media.ready.clone(),
        FlightOutcome::NoResult => Vec::new(),
        FlightOutcome::Failed(error) => {
            tracing::warn!(%error, "Media flight failed");
            vec![notice("媒体下载失败，已跳过发送。".to_string())]
        }
    }
}

/// Parse `text` and render the result, mapping everything into a cloneable
/// [`FlightOutcome`] so identical concurrent requests can share it.
async fn run_parse_render(engine: &ParserEngine, text: &str) -> FlightOutcome {
    let failed = |stage: &str, error: ParserError| {
        tracing::warn!("Failed to {stage}: {error}");
        match error.limit_notice() {
            Some(text) => rendered(vec![notice(text)]),
            None => FlightOutcome::Failed(Arc::from(error.to_string())),
        }
    };
    let parsed = match engine.parse(text).await {
        Ok(Some(result)) => result,
        Ok(None) => return FlightOutcome::NoResult,
        Err(error) => return failed("parse", error),
    };
    match engine.render_parts(&parsed).await {
        Ok(reply) => FlightOutcome::Rendered(Arc::new(reply)),
        Err(error) => failed("render", error),
    }
}

fn notice(text: String) -> RenderOutput {
    MessageOutput::from_segment(MessageSegment::failure_notice(text)).into()
}

fn rendered(ready: Vec<RenderOutput>) -> FlightOutcome {
    FlightOutcome::Rendered(Arc::new(Rendered {
        ready,
        ..Rendered::default()
    }))
}

/// How long downloaded media is kept.
const MEDIA_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// How long a yt-dlp staging directory is left alone. No download runs for
/// longer, so an older one belongs to a process that was killed.
const STAGING_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// Prefix of the directories yt-dlp downloads into before the finished file
/// is moved out.
const STAGING_PREFIX: &str = ".karta-ytdlp-";

/// Keep the downloaded media within its age and size limits.
pub(crate) async fn run_cache_cleanup(engine: Arc<ParserEngine>, data_path: PathBuf) {
    let max_bytes = engine.config().cache_max_size_bytes();
    // The directory walks are synchronous; keep them off the async runtime.
    let result = tokio::task::spawn_blocking(move || {
        let ytdlp_dir = Config::ytdlp_dir(&data_path);
        remove_abandoned_staging_dirs(&ytdlp_dir);
        sweep_dirs(
            &[&Config::cache_dir(&data_path), &ytdlp_dir],
            MEDIA_MAX_AGE,
            max_bytes,
        )
    })
    .await;

    match result {
        Ok(Ok(0)) => {}
        Ok(Ok(removed)) => tracing::info!("Cache cleanup: removed {removed} old files"),
        Ok(Err(e)) => tracing::warn!("Cache cleanup failed: {e}"),
        Err(e) => tracing::warn!("Cache cleanup task failed: {e}"),
    }
}

fn remove_abandoned_staging_dirs(ytdlp_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(ytdlp_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let is_staging = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(STAGING_PREFIX));
        let is_abandoned = entry.metadata().is_ok_and(|metadata| {
            metadata.is_dir()
                && metadata
                    .modified()
                    .is_ok_and(|at| at.elapsed().is_ok_and(|age| age > STAGING_MAX_AGE))
        });
        if is_staging
            && is_abandoned
            && let Err(e) = std::fs::remove_dir_all(entry.path())
        {
            tracing::warn!("Failed to remove {:?}: {e}", entry.path());
        }
    }
}

/// When the Bilibili cookie refresh check repeats: 00:00 and 12:00.
const BILI_COOKIE_REFRESH_CRON: &str = "0 0 0,12 * * *";

/// Cron schedule for the Bilibili cookie refresh check, or `None` when
/// `bili_cookie_auto_refresh` is off, in which case it does not run at
/// startup either.
pub(crate) fn bili_cookie_refresh_schedule(config: &karta_core::Config) -> Option<&'static str> {
    config
        .bili_cookie_auto_refresh
        .then_some(BILI_COOKIE_REFRESH_CRON)
}

/// One Bilibili cookie refresh check, logged.
pub(crate) async fn refresh_bili_cookie(credential_manager: &CredentialManager) {
    match credential_manager.refresh_if_requested().await {
        Ok(RefreshOutcome::Refreshed) => tracing::info!("Bilibili cookie refreshed"),
        Ok(RefreshOutcome::NotNeeded) => {
            tracing::debug!("Bilibili cookie does not need a refresh yet");
        }
        Ok(RefreshOutcome::NoCredential) => {}
        Ok(RefreshOutcome::MissingRefreshToken) => tracing::info!(
            "Bilibili cookie has no ac_time_value, so it cannot be refreshed automatically; \
             log in with /login bilibili or add ac_time_value to bili_cookie"
        ),
        Err(e) => tracing::warn!("Bilibili cookie refresh failed: {}", e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_abandoned_staging_dirs_are_removed() {
        let dir = tempfile::tempdir().expect("temp dir");
        let old = std::time::SystemTime::now() - 2 * STAGING_MAX_AGE;
        let make = |name: &str, modified: Option<std::time::SystemTime>| {
            let path = dir.path().join(name);
            std::fs::create_dir(&path).expect("create dir");
            std::fs::write(path.join("video.part"), b"x").expect("write file");
            if let Some(modified) = modified {
                std::fs::File::open(&path)
                    .and_then(|dir| dir.set_modified(modified))
                    .expect("set mtime");
            }
            path
        };
        let abandoned = make(".karta-ytdlp-video-1-0", Some(old));
        let active = make(".karta-ytdlp-video-2-0", None);
        let unrelated = make("notes", Some(old));

        remove_abandoned_staging_dirs(dir.path());
        remove_abandoned_staging_dirs(&dir.path().join("missing"));

        assert!(!abandoned.exists());
        assert!(active.exists());
        assert!(unrelated.exists(), "not ours to delete");
    }
}
