//! What Tide changes in the account: likes and playlists, asked the way the web player asks.
//! Nothing here runs unless the listener pressed something.

use anyhow::{Context, Result};
use serde_json::{Value, json};

use super::Client;

/// Where the web player keeps playlists, and the list of yours.
const PLAYLISTS: &str = "https://spclient.wg.spotify.com/playlist/v2";

fn track_uris(ids: &[String]) -> Vec<String> {
    ids.iter().map(|id| format!("spotify:track:{id}")).collect()
}

/// A change to a playlist (or to the list of playlists), as the web player writes it.
/// Making one takes the operations alone: Spotify refuses anything else there.
fn changes(op: Value) -> Value {
    let delta = json!({ "ops": [op], "info": { "source": { "client": "WEBPLAYER" } } });
    json!({ "deltas": [delta], "wantResultingRevisions": false, "wantSyncResult": false, "nonces": [] })
}

fn named(name: &str) -> Value {
    json!({ "kind": "UPDATE_LIST_ATTRIBUTES", "updateListAttributes": { "newAttributes": {
        "values": { "name": name, "formatAttributes": [], "pictureSize": [] }, "noValue": [] } } })
}

/// Where songs go: before the one with `uid`, or at the end.
fn position(before: Option<&str>) -> Value {
    match before {
        Some(uid) => json!({ "moveType": "BEFORE_UID", "fromUid": uid }),
        None => json!({ "moveType": "BOTTOM_OF_PLAYLIST", "fromUid": null }),
    }
}

impl Client {
    async fn mutate(&self, operation: &str, variables: Value) -> Result<()> {
        let body = json!({
            "operationName": operation,
            "variables": variables,
            "extensions": {"persistedQuery": {"version": 1, "sha256Hash": self.hash(operation)?}},
        });
        let answer: Value = self.send(operation, "https://api-partner.spotify.com/pathfinder/v2/query", &body).await?;
        if let Some(why) = answer["errors"][0]["message"].as_str() {
            anyhow::bail!("Spotify's {operation} failed: {why}");
        }
        Ok(())
    }

    /// Sent once: a change tried twice could be made twice.
    async fn send(&self, step: &str, url: &str, body: &Value) -> Result<Value> {
        let resp = self
            .http
            .post(url)
            .bearer_auth(&self.access_token)
            .header("Client-Token", &self.client_token)
            .header("Spotify-App-Version", &self.client_version)
            .header("Accept", "application/json")
            .header("App-Platform", "WebPlayer")
            .json(body)
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;
        let status = resp.status();
        if !status.is_success() {
            // The list of playlists is filed under the user's name: nothing of its answer is kept.
            let why = if step == "library" { String::new() } else { resp.text().await.unwrap_or_default().chars().take(160).collect() };
            anyhow::bail!("{step}: {status} {why}");
        }
        Ok(resp.json().await.unwrap_or_default())
    }

    /// The signed-in user's id, which the list of their playlists is filed under.
    async fn user(&self) -> Result<String> {
        let profile = self.query("profileAttributes", json!({})).await?;
        let me = &profile["data"]["me"]["profile"];
        me["username"]
            .as_str()
            .or_else(|| me["uri"].as_str()?.strip_prefix("spotify:user:"))
            .map(str::to_owned)
            .context("Spotify didn't say who is signed in")
    }

    async fn change_rootlist(&self, op: Value) -> Result<()> {
        let user = self.user().await?;
        let user: String = url::form_urlencoded::byte_serialize(user.as_bytes()).collect();
        self.send("library", &format!("{PLAYLISTS}/user/{user}/rootlist/changes"), &changes(op)).await.map(drop)
    }

    pub async fn like(&self, id: &str, like: bool) -> Result<()> {
        let operation = if like { "addToLibrary" } else { "removeFromLibrary" };
        self.mutate(operation, json!({ "libraryItemUris": track_uris(&[id.to_owned()]) })).await
    }

    pub async fn add_to_playlist(&self, playlist: &str, ids: &[String]) -> Result<()> {
        let variables = json!({ "playlistUri": format!("spotify:playlist:{playlist}"), "playlistItemUris": track_uris(ids), "newPosition": position(None) });
        self.mutate("addToPlaylist", variables).await
    }

    /// `uid` names one place in the list: the same song twice has two.
    pub async fn remove_from_playlist(&self, playlist: &str, uid: &str) -> Result<()> {
        self.mutate("removeFromPlaylist", json!({ "playlistUri": format!("spotify:playlist:{playlist}"), "uids": [uid] })).await
    }

    pub async fn move_in_playlist(&self, playlist: &str, uid: &str, before: Option<&str>) -> Result<()> {
        let variables = json!({ "playlistUri": format!("spotify:playlist:{playlist}"), "uids": [uid], "newPosition": position(before) });
        self.mutate("moveItemsInPlaylist", variables).await
    }

    /// A new playlist, in the library, with `ids` in it.
    pub async fn create_playlist(&self, name: &str, ids: &[String]) -> Result<()> {
        let made = self.send("create", &format!("{PLAYLISTS}/playlist"), &json!({ "ops": [named(name)] })).await?;
        let uri = made["uri"].as_str().context("Spotify made no playlist")?;
        let timestamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_millis().to_string();
        let item = json!({ "uri": uri, "attributes": { "timestamp": timestamp, "formatAttributes": [], "availableSignals": [] } });
        self.change_rootlist(json!({ "kind": "ADD", "add": { "addFirst": true, "items": [item] } })).await?;
        if !ids.is_empty() {
            self.add_to_playlist(uri.trim_start_matches("spotify:playlist:"), ids).await?;
        }
        Ok(())
    }

    pub async fn rename_playlist(&self, playlist: &str, name: &str) -> Result<()> {
        self.send("rename", &format!("{PLAYLISTS}/playlist/{playlist}/changes"), &changes(named(name))).await.map(drop)
    }

    /// Out of the library, which is what Spotify's own Delete does.
    pub async fn delete_playlist(&self, playlist: &str) -> Result<()> {
        let items = json!([{ "uri": format!("spotify:playlist:{playlist}") }]);
        self.change_rootlist(json!({ "kind": "REM", "rem": { "itemsAsKey": true, "items": items } })).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changes_are_written_as_the_web_player_writes_them() {
        assert_eq!(position(None)["moveType"], "BOTTOM_OF_PLAYLIST");
        assert_eq!(position(Some("ab"))["fromUid"], "ab");
        assert_eq!(changes(named("Ruta"))["deltas"][0]["ops"][0]["updateListAttributes"]["newAttributes"]["values"]["name"], "Ruta");
        assert_eq!(track_uris(&["x".to_owned()]), ["spotify:track:x"]);
    }
}
