use kovi::bot::runtimebot::RuntimeBot;

/// Turn Kovi's own access control for this plugin off.
///
/// `access_control` in `config.json` is enforced by the message handler:
/// Kovi checks only the group list for group messages, so it can neither
/// refuse a user there nor admit one. Kovi also restores the lists it saved
/// on the last exit, which would keep applying after the config changed.
pub(crate) fn disable_framework_access_control(bot: &RuntimeBot, plugin_name: &str) {
    if let Err(e) = bot.set_plugin_access_control(plugin_name, false) {
        tracing::error!("Failed to turn off Kovi's access control: {}", e);
    }
}
