//! Settings › Connections › Spotify Canvas: the switch. The sign-in itself is the one of the
//! transfer section above.

use egui::Ui;

use super::App;
use super::pages::{setting_row, settings_section, toggle};

pub(super) fn settings(app: &mut App, ui: &mut Ui) {
    settings_section(ui, crate::tr!("settings-spotify-canvas"), None, None, |ui| {
        setting_row(ui, crate::tr!("settings-animated-covers"), Some(crate::tr!("settings-spotify-canvas-desc")), |ui| {
            toggle(ui, &mut app.animated_covers, crate::tr!("settings-animated-covers"));
        });
    });
}
