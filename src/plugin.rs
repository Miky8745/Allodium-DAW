//! The plugin registry — ports Allodium-tauri's `src/lib/plugins/
//! registry.ts` shape (a `PluginDef` with `assign`/`remove`/`open` hooks,
//! assignable per channel via `Channel::plugin`) to this rewrite's own
//! native/entity-based world. See `docs/stage-11-plugin-system.md`.
//!
//! The original's `open` hook is a plain closure because its plugin
//! window is a reactive store the whole app can reach from anywhere;
//! here, actually opening a floating panel needs `Entity`/`Window`
//! context only `ChannelRack`/`AppShell` have, so `open` isn't part of
//! this registry at all — `ChannelRack::open_plugin_window` (added
//! alongside the Channel Rack's row-menu wiring) does that part directly
//! instead of indirecting through a stored function pointer for one
//! plugin.
//!
//! Bloom (`crate::instrument`) is the only plugin today; a second one
//! would add its own `const …_ID`, its own `assign`/`remove` pair here,
//! and its own match arm in `ChannelRack::open_plugin_window`.

use crate::instrument::InstrumentSettings;
use crate::project::Channel;

pub const BLOOM_ID: &str = "bloom";

pub struct PluginDef {
    pub id: &'static str,
    pub name: &'static str,
    /// Turns the plugin on for a freshly assigned channel.
    pub assign: fn(&mut Channel),
    /// Clears the plugin's per-channel state when it's removed.
    pub remove: fn(&mut Channel),
}

pub const PLUGINS: &[PluginDef] = &[PluginDef {
    id: BLOOM_ID,
    name: "Bloom",
    assign: |ch| ch.instrument.enabled = true,
    remove: |ch| ch.instrument = InstrumentSettings::default(),
}];

pub fn plugin_by_id(id: &str) -> Option<&'static PluginDef> {
    PLUGINS.iter().find(|p| p.id == id)
}

pub fn channel_plugin(ch: &Channel) -> Option<&'static PluginDef> {
    if ch.plugin.is_empty() { None } else { plugin_by_id(&ch.plugin) }
}

/// Assigns (replacing any other) plugin to a channel.
pub fn assign_plugin(ch: &mut Channel, plugin_id: &str) {
    let Some(plugin) = plugin_by_id(plugin_id) else { return };
    if ch.plugin == plugin_id {
        return;
    }
    if let Some(current) = channel_plugin(ch) {
        (current.remove)(ch);
    }
    ch.plugin = plugin_id.to_string();
    (plugin.assign)(ch);
}

pub fn remove_plugin(ch: &mut Channel) {
    if let Some(current) = channel_plugin(ch) {
        (current.remove)(ch);
    }
    ch.plugin.clear();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_channel() -> Channel {
        Channel {
            id: 1,
            name: String::new(),
            sample_path: String::new(),
            muted: false,
            soloed: false,
            pan: 0.5,
            volume: 0.8,
            mixer_track: 0,
            color: 0,
            plugin: String::new(),
            instrument: Default::default(),
        }
    }

    #[test]
    fn assigning_bloom_turns_it_on() {
        let mut ch = test_channel();
        assign_plugin(&mut ch, BLOOM_ID);
        assert_eq!(ch.plugin, BLOOM_ID);
        assert!(ch.instrument.enabled);
    }

    #[test]
    fn removing_resets_instrument_settings() {
        let mut ch = test_channel();
        assign_plugin(&mut ch, BLOOM_ID);
        ch.instrument.cutoff = 500.0;
        remove_plugin(&mut ch);
        assert!(ch.plugin.is_empty());
        assert!(!ch.instrument.enabled);
        assert_eq!(ch.instrument.cutoff, crate::instrument::CUTOFF_MAX);
    }
}
