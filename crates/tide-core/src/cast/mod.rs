//! Google Cast speakers, screens and groups on the local network.
//!
//! They announce themselves with mDNS and do not run Spotify until an app starts it there, so
//! Spotify's own list of devices does not have them. After [`start`] a device is an ordinary Spotify
//! Connect device with the id of its [`Speaker`], and playback can move to it.
mod sign_in;

use crate::{ApiClient, SpClient, SpotifyError};
use mdns_sd::{ServiceDaemon, ServiceEvent};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const SERVICE: &str = "_googlecast._tcp.local.";
/// A device from the search before that has not answered by then is gone.
const SETTLED: Duration = Duration::from_secs(5);
/// A network with more than this is not a home.
const MOST: usize = 128;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Speaker {
    /// Its Spotify Connect id, once Spotify runs there.
    pub id: String,
    pub name: String,
    pub model: String,
    /// It has a screen.
    pub video: bool,
    address: IpAddr,
    port: u16,
}

impl Speaker {
    pub fn new(name: &str, model: &str, capabilities: &str, address: IpAddr, port: u16) -> Option<Self> {
        let name = name.trim();
        (!name.is_empty()).then(|| Self {
            id: sign_in::device_id(name),
            name: name.into(),
            model: model.trim().into(),
            video: capabilities.parse::<u32>().is_ok_and(|bits| bits & 1 != 0),
            address,
            port,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Problem {
    /// It did not answer.
    Silent,
    /// It is not a genuine Cast device.
    Fake,
    /// Spotify did not start there, or did not accept the account.
    Refused,
}

/// What a search found so far.
struct Found {
    /// By the name of the service, which stays the same when a device is renamed.
    here: BTreeMap<String, Speaker>,
    /// From the search before, until it has settled.
    before: Vec<Speaker>,
}

impl Found {
    fn list(&self) -> Vec<Speaker> {
        let mut list: Vec<Speaker> = Vec::new();
        for speaker in self.here.values().chain(&self.before) {
            if list.iter().all(|s| s.id != speaker.id) {
                list.push(speaker.clone());
            }
        }
        list.sort_by_cached_key(|s| s.name.to_lowercase());
        list
    }
    fn add(&mut self, service: &str, speaker: Speaker) {
        if self.here.len() < MOST || self.here.contains_key(service) {
            self.here.insert(service.into(), speaker);
        }
    }
}

/// Looks for devices until `stop`, and calls `show` with all of them whenever that changes. `before`
/// is what an earlier search found.
pub fn search(stop: &AtomicBool, before: Vec<Speaker>, mut show: impl FnMut(Vec<Speaker>)) {
    let Ok(daemon) = ServiceDaemon::new() else { return };
    if let Ok(events) = daemon.browse(SERVICE) {
        let start = Instant::now();
        let mut shown = before.clone();
        let mut found = Found { here: BTreeMap::new(), before };
        while !stop.load(Ordering::Relaxed) {
            match events.recv_timeout(Duration::from_millis(250)) {
                Ok(ServiceEvent::ServiceResolved(service)) => {
                    let text = |key| service.get_property_val_str(key).unwrap_or_default();
                    // A link-local IPv6 address needs its interface too, and there is IPv4 then.
                    let address = service
                        .get_addresses()
                        .iter()
                        .map(|a| a.to_ip_addr())
                        .filter(|a| match a {
                            IpAddr::V4(_) => true,
                            IpAddr::V6(a) => !a.is_unicast_link_local(),
                        })
                        .min();
                    if let Some(speaker) = address
                        .and_then(|a| Speaker::new(text("fn"), text("md"), text("ca"), a, service.get_port()))
                    {
                        found.add(service.get_fullname(), speaker);
                    }
                }
                Ok(ServiceEvent::ServiceRemoved(_, name)) => {
                    found.here.remove(&name);
                }
                Ok(_) => (),
                Err(_) if events.is_disconnected() => break,
                Err(_) => (),
            }
            if start.elapsed() > SETTLED {
                found.before.clear();
            }
            let list = found.list();
            if list != shown {
                shown = list.clone();
                show(list);
            }
        }
    }
    let _ = daemon.shutdown();
}

/// Starts Spotify on `speaker` and signs it in. It shows up in Spotify's list of devices afterwards.
pub async fn start(api: &ApiClient, speaker: Speaker) -> Result<(), Problem> {
    let api = api.clone();
    let runtime = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        sign_in::start(speaker.address, speaker.port, &speaker.name, |client, device| {
            Ok(runtime.block_on(device_token(&api, client, device))?)
        })
        .map_err(|e| {
            if e.is::<sign_in::Silent>() {
                Problem::Silent
            } else if e.is::<sign_in::Fake>() {
                Problem::Fake
            } else {
                Problem::Refused
            }
        })
    })
    .await
    .unwrap_or(Err(Problem::Refused))
}

/// A token for the Spotify client that runs on the device, and for that device only.
async fn device_token(api: &ApiClient, client: &str, device: &str) -> Result<String, SpotifyError> {
    let body = json!({ "clientId": client, "deviceId": device }).to_string().into_bytes();
    let token = SpClient::new(api.clone()).client_token_cached().await?;
    // JSON that is called text, as Spotify's web player sends it.
    let headers = [("Content-Type", "text/plain;charset=UTF-8"), ("Accept", "application/json"), ("client-token", &token)];
    let reply = api
        .post_bytes_with_headers("https://spclient.wg.spotify.com/device-auth/v1/refresh", body, &headers)
        .await?;
    let reply: Value = serde_json::from_slice(&reply)?;
    reply["accessToken"]
        .as_str()
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| SpotifyError::Status { status: 200, body: "device-auth: no token".into() })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn speaker(name: &str, last: u8) -> Speaker {
        Speaker::new(name, "Nest Audio", "199172", IpAddr::from([192, 168, 1, last]), 8009).unwrap()
    }

    #[test]
    fn a_screen_is_told_from_a_speaker() {
        assert!(!speaker("Kitchen", 2).video);
        let tv = Speaker::new(" Living room ", "Chromecast", "4101", IpAddr::from([192, 168, 1, 3]), 8009).unwrap();
        assert!(tv.video && tv.name == "Living room");
        assert!(Speaker::new(" ", "Chromecast", "", IpAddr::from([192, 168, 1, 3]), 8009).is_none());
    }

    #[test]
    fn devices_of_the_last_search_stay_until_the_new_one_has_settled() {
        let mut found = Found { here: BTreeMap::new(), before: vec![speaker("Kitchen", 2), speaker("Attic", 3)] };
        found.add("a", speaker("Kitchen", 9));
        let list = found.list();
        assert_eq!(list.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["Attic", "Kitchen"]);
        // The new address counts.
        assert_eq!(list[1], speaker("Kitchen", 9));
        found.before.clear();
        assert_eq!(found.list().len(), 1);
    }

    /// Announces a device on this computer and finds it.
    #[test]
    #[ignore = "needs a network that passes multicast on"]
    fn an_announced_device_is_found() {
        let daemon = ServiceDaemon::new().unwrap();
        let text = [("fn", "Kitchen speaker"), ("md", "Nest Audio"), ("ca", "199172")];
        let info = mdns_sd::ServiceInfo::new(SERVICE, "Nest-Audio-1", "nest-1.local.", "", 8009, &text[..]).unwrap().enable_addr_auto();
        daemon.register(info).unwrap();
        let stop = AtomicBool::new(false);
        let mut seen = Vec::new();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_secs(8));
                stop.store(true, Ordering::Relaxed)
            });
            search(&stop, Vec::new(), |list| {
                seen = list;
                stop.store(true, Ordering::Relaxed)
            });
        });
        let _ = daemon.shutdown();
        assert_eq!(seen.first().map(|s| (s.name.as_str(), s.model.as_str(), s.video)), Some(("Kitchen speaker", "Nest Audio", false)));
    }
}
