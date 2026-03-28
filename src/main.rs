use std::sync::mpsc;
use std::time::Duration;
use std::{fs, thread};

use clap::Parser;
use evdev::{Device, InputEventKind, Key, RelativeAxisType};
use log::{error, info, warn};
use serde::Deserialize;

/// Control Home Assistant media player volume with a Microsoft Surface Dial.
#[derive(Parser)]
#[command(name = "surface-dial-hass")]
struct Args {
    /// Path to configuration file
    #[arg(short, long, default_value = "config.toml")]
    config: std::path::PathBuf,
}

#[derive(Deserialize)]
struct Config {
    homeassistant: HaConfig,
    media_player: MediaPlayerConfig,
    #[serde(default)]
    dial: DialConfig,
}

#[derive(Deserialize)]
struct HaConfig {
    url: String,
    token: String,
}

#[derive(Deserialize)]
struct MediaPlayerConfig {
    entity_id: String,
    #[serde(default = "default_volume_step")]
    volume_step: f64,
}

#[derive(Deserialize)]
struct DialConfig {
    #[serde(default = "default_device_name")]
    device_name: String,
    #[serde(default = "default_debounce_ms")]
    debounce_ms: u64,
}

impl Default for DialConfig {
    fn default() -> Self {
        Self {
            device_name: default_device_name(),
            debounce_ms: default_debounce_ms(),
        }
    }
}

fn default_volume_step() -> f64 {
    0.02
}
fn default_device_name() -> String {
    "Surface Dial System Multi Axis".into()
}
fn default_debounce_ms() -> u64 {
    50
}

// Events sent from the evdev reader thread to the main thread.
enum DialEvent {
    Rotate(i32),
    ButtonPress,
    Connected,
}

struct HaClient {
    base_url: String,
    token: String,
    agent: ureq::Agent,
}

impl HaClient {
    fn new(config: &HaConfig) -> Self {
        Self {
            base_url: config.url.trim_end_matches('/').to_string(),
            token: config.token.clone(),
            agent: ureq::AgentBuilder::new()
                .timeout(Duration::from_secs(5))
                .build(),
        }
    }

    fn get_volume(&self, entity_id: &str) -> Result<f64, Box<dyn std::error::Error>> {
        let url = format!("{}/api/states/{}", self.base_url, entity_id);
        let resp: serde_json::Value = self
            .agent
            .get(&url)
            .set("Authorization", &format!("Bearer {}", self.token))
            .call()?
            .into_json()?;
        Ok(resp["attributes"]["volume_level"].as_f64().unwrap_or(0.5))
    }

    fn set_volume(
        &self,
        entity_id: &str,
        volume: f64,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let url = format!("{}/api/services/media_player/volume_set", self.base_url);
        self.agent
            .post(&url)
            .set("Authorization", &format!("Bearer {}", self.token))
            .send_json(serde_json::json!({
                "entity_id": entity_id,
                "volume_level": volume,
            }))?;
        Ok(())
    }

    fn toggle_mute(&self, entity_id: &str) -> Result<(), Box<dyn std::error::Error>> {
        let url = format!("{}/api/states/{}", self.base_url, entity_id);
        let resp: serde_json::Value = self
            .agent
            .get(&url)
            .set("Authorization", &format!("Bearer {}", self.token))
            .call()?
            .into_json()?;
        let is_muted = resp["attributes"]["is_volume_muted"]
            .as_bool()
            .unwrap_or(false);

        let url = format!("{}/api/services/media_player/volume_mute", self.base_url);
        self.agent
            .post(&url)
            .set("Authorization", &format!("Bearer {}", self.token))
            .send_json(serde_json::json!({
                "entity_id": entity_id,
                "is_volume_muted": !is_muted,
            }))?;
        Ok(())
    }
}

fn find_device(name: &str) -> Option<Device> {
    evdev::enumerate()
        .find(|(_, d)| d.name().map_or(false, |n| n.contains(name)))
        .map(|(_, d)| d)
}

fn wait_for_device(name: &str) -> Device {
    loop {
        if let Some(dev) = find_device(name) {
            info!("Connected to: {}", dev.name().unwrap_or("unknown"));
            return dev;
        }
        thread::sleep(Duration::from_secs(2));
    }
}

/// Runs in a dedicated thread. Reads evdev events from the Surface Dial and
/// forwards them over the channel. Handles disconnect/reconnect automatically.
fn event_reader(device_name: String, tx: mpsc::Sender<DialEvent>) {
    loop {
        let mut device = wait_for_device(&device_name);
        if tx.send(DialEvent::Connected).is_err() {
            return;
        }

        loop {
            match device.fetch_events() {
                Ok(events) => {
                    for event in events {
                        let dial_event = match event.kind() {
                            InputEventKind::RelAxis(RelativeAxisType::REL_DIAL) => {
                                Some(DialEvent::Rotate(event.value()))
                            }
                            InputEventKind::Key(Key::BTN_0) if event.value() == 1 => {
                                Some(DialEvent::ButtonPress)
                            }
                            _ => None,
                        };
                        if let Some(e) = dial_event {
                            if tx.send(e).is_err() {
                                return;
                            }
                        }
                    }
                }
                Err(e) => {
                    warn!("Device disconnected: {}", e);
                    break;
                }
            }
        }
    }
}

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let args = Args::parse();

    let config_str = fs::read_to_string(&args.config).unwrap_or_else(|e| {
        eprintln!("Failed to read config {:?}: {}", args.config, e);
        std::process::exit(1);
    });
    let config: Config = toml::from_str(&config_str).unwrap_or_else(|e| {
        eprintln!("Invalid config: {}", e);
        std::process::exit(1);
    });

    info!("surface-dial-hass starting");
    info!("HA: {}", config.homeassistant.url);
    info!("Entity: {}", config.media_player.entity_id);
    info!(
        "Volume step: {:.1}%",
        config.media_player.volume_step * 100.0
    );

    let ha = HaClient::new(&config.homeassistant);
    let entity_id = config.media_player.entity_id.clone();
    let step = config.media_player.volume_step;
    let debounce = Duration::from_millis(config.dial.debounce_ms);

    let (tx, rx) = mpsc::channel();
    let device_name = config.dial.device_name.clone();
    thread::spawn(move || event_reader(device_name, tx));

    let mut volume = 0.5;

    loop {
        let event = match rx.recv() {
            Ok(e) => e,
            Err(_) => break,
        };

        match event {
            DialEvent::Connected => match ha.get_volume(&entity_id) {
                Ok(v) => {
                    volume = v;
                    info!("Synced volume: {:.0}%", volume * 100.0);
                }
                Err(e) => warn!("Failed to sync volume: {}", e),
            },

            DialEvent::Rotate(val) => {
                // Debounce: wait briefly then drain any queued rotation events
                // so we send a single volume_set for rapid dial spins.
                let mut total = val;
                thread::sleep(debounce);
                while let Ok(e) = rx.try_recv() {
                    match e {
                        DialEvent::Rotate(v) => total += v,
                        DialEvent::ButtonPress => {
                            if let Err(e) = ha.toggle_mute(&entity_id) {
                                error!("Mute toggle failed: {}", e);
                            }
                        }
                        DialEvent::Connected => {
                            if let Ok(v) = ha.get_volume(&entity_id) {
                                volume = v;
                            }
                        }
                    }
                }
                volume = (volume + total as f64 * step).clamp(0.0, 1.0);
                info!("Volume: {:.0}%", volume * 100.0);
                if let Err(e) = ha.set_volume(&entity_id, volume) {
                    error!("Set volume failed: {}", e);
                }
            }

            DialEvent::ButtonPress => {
                info!("Toggling mute");
                if let Err(e) = ha.toggle_mute(&entity_id) {
                    error!("Mute toggle failed: {}", e);
                }
            }
        }
    }
}
