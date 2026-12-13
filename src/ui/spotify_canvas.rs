//! Settings › Connections › Spotify Canvas. The sign-in itself is the one of the transfer
//! section above; here are the switch and pasting the `sp_dc` cookie by hand.

use egui::Ui;

use super::App;
use super::pages::{divider, setting_row, settings_section, toggle};
use super::widgets::pill;
use crate::transfer::Account;
use crate::transfer::spotify::canvas::extract_sp_dc;

pub(super) fn settings(app: &mut App, ui: &mut Ui) {
    let signed_out = matches!(*app.transfer.account.lock().unwrap(), Account::SignedOut | Account::Failed(_));
    settings_section(ui, crate::tr!("settings-spotify-canvas"), None, None, |ui| {
        setting_row(ui, crate::tr!("settings-animated-covers"), Some(crate::tr!("settings-spotify-canvas-desc")), |ui| {
            toggle(ui, &mut app.animated_covers, crate::tr!("settings-animated-covers"));
        });
        if !signed_out {
            return;
        }
        divider(ui);
        let id = egui::Id::unique("spotify-sp-dc");
        let mut typed: String = ui.data_mut(|d| d.get_temp(id)).unwrap_or_default();
        let mut save = false;
        setting_row(ui, crate::tr!("settings-spotify-cookie"), Some(crate::tr!("settings-spotify-cookie-desc")), |ui| {
            save = pill(ui, crate::tr!("settings-spotify-cookie-save"), None, false).clicked();
            let edit = egui::TextEdit::singleline(&mut typed).password(true).hint_text("sp_dc").desired_width(120.0);
            let name = crate::tr!("settings-spotify-cookie");
            let resp = ui.add(edit);
            resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::TextInput, true, name));
            save |= resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        });
        if save && !typed.trim().is_empty() {
            match extract_sp_dc(&typed) {
                Some(cookie) => {
                    app.transfer.set_cookie(Some(cookie), &app.backend);
                    typed.clear();
                }
                None => app.toast(crate::tr!("settings-spotify-cookie-bad")),
            }
        }
        ui.data_mut(|d| d.insert_temp(id, typed));
    });
}
