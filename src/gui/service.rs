//! The window while the node's P2Pool service runs: it shows the service
//! read-only from the files the service writes (`p2pool/service-status.json`
//! and the server's `sv2-status.json`), and never starts a second server or
//! P2Pool. It never takes the owner lock either.
use crate::stratum_v2::service::{ServiceState, ServiceStatus};
use eframe::egui;
use std::path::Path;
use std::time::{Duration, Instant};

/// How often the files are read again.
const READ_EVERY: Duration = Duration::from_secs(1);

/// The lines the screen shows: versions, state, the update settings and
/// sentence, and the devices the server sees.
pub fn lines(status: Option<&ServiceStatus>, sv2: Option<&serde_json::Value>) -> Vec<String> {
    let mut lines = Vec::new();
    match status {
        Some(status) => {
            lines.push(format!("Pickaxe {}", status.pickaxe));
            lines.push(match &status.p2pool {
                Some(tag) => format!(
                    "P2Pool {tag} ({})",
                    if status.signed { "signed" } else { "unsigned" }
                ),
                None => "P2Pool not installed yet".to_owned(),
            });
            lines.push(format!("State: {}", state_text(status.state)));
            lines.push(
                if status.auto_update {
                    "Updates: automatic"
                } else {
                    "Updates: by hand"
                }
                .to_owned(),
            );
            if let Some(sentence) = &status.last_update {
                lines.push(sentence.clone());
            }
        }
        None => lines.push("Waiting for the service's status".to_owned()),
    }
    if let Some(devices) = sv2.and_then(|sv2| sv2["device_details"].as_array()) {
        let connected = devices
            .iter()
            .filter(|device| device["connected"].as_bool() == Some(true))
            .count();
        lines.push(format!(
            "{} device{}, {connected} connected",
            devices.len(),
            if devices.len() == 1 { "" } else { "s" }
        ));
    }
    lines
}

fn state_text(state: ServiceState) -> &'static str {
    match state {
        ServiceState::Starting => "starting",
        ServiceState::Running => "running",
        ServiceState::Updating => "updating P2Pool",
        ServiceState::RolledBack => "running (the last update was rolled back)",
        ServiceState::Stopping => "stopping",
    }
}

/// What was read last, kept between frames.
#[derive(Clone)]
struct Seen {
    at: Instant,
    status: Option<ServiceStatus>,
    sv2: Option<serde_json::Value>,
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// The service screen. Returns true when the miner asks for the setup.
pub fn show(ui: &mut egui::Ui, home: &Path, config_path: &Path) -> bool {
    let id = egui::Id::unique("pickaxe.service.seen");
    let seen = ui
        .data(|data| data.get_temp::<Seen>(id))
        .filter(|seen| seen.at.elapsed() < READ_EVERY)
        .unwrap_or_else(|| {
            let seen = Seen {
                at: Instant::now(),
                status: read_json(&home.join("service-status.json")),
                sv2: read_json(&crate::stratum_v2::command::status_path(config_path)),
            };
            ui.data_mut(|data| data.insert_temp(id, seen.clone()));
            seen
        });
    let mut setup = false;
    egui::Panel::top("service-bar").show(ui, |ui| {
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Pickaxe").size(20.0).strong());
            ui.label(egui::RichText::new("P2Pool service").monospace());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                super::updates::bar_button(ui);
                setup = ui.button("Open the setup").clicked();
            });
        });
        ui.add_space(4.0);
    });
    egui::CentralPanel::default().show(ui, |ui| {
        ui.add_space(8.0);
        ui.heading("Your node's service runs P2Pool");
        ui.label(
            "The node started Pickaxe's P2Pool service, which runs the ASIC server and \
             P2Pool and keeps them updated. Stop or start it from the node. This window \
             starts no second server.",
        );
        ui.add_space(8.0);
        for line in lines(seen.status.as_ref(), seen.sv2.as_ref()) {
            ui.label(line);
        }
    });
    ui.ctx().request_repaint_after(READ_EVERY);
    setup
}

#[cfg(test)]
mod tests {
    use super::*;

    // What: the service screen's lines from the service's status and the
    // server's status file.
    // Look here if: the window shows the wrong version, state or devices
    // while the node's service runs.
    #[test]
    fn service_lines_show_versions_state_devices_and_the_last_update() {
        let status = ServiceStatus {
            pickaxe: "0.0.9".into(),
            p2pool: Some("v0.0.2-alpha".into()),
            signed: true,
            state: ServiceState::Running,
            auto_update: true,
            last_update: Some("Updated P2Pool v0.0.1-alpha to v0.0.2-alpha".into()),
        };
        let sv2 = serde_json::json!({
            "device_details": [
                {"label": "s19", "connected": true},
                {"label": "s21", "connected": false},
            ]
        });
        let lines = lines(Some(&status), Some(&sv2));
        let has = |text: &str| lines.iter().any(|line| line.contains(text));
        for text in [
            "Pickaxe 0.0.9",
            "P2Pool v0.0.2-alpha (signed)",
            "running",
            "Updated P2Pool v0.0.1-alpha to v0.0.2-alpha",
            "2 devices, 1 connected",
        ] {
            assert!(has(text), "{text} missing from {lines:?}");
        }
        let waiting = super::lines(None, None);
        assert_eq!(waiting, ["Waiting for the service's status"]);
        let unsigned = ServiceStatus {
            p2pool: None,
            signed: false,
            ..status
        };
        assert!(super::lines(Some(&unsigned), None)
            .iter()
            .any(|line| line == "P2Pool not installed yet"));
    }
}
