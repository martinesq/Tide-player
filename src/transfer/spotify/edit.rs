//! What Tide changes in the account: likes and playlists, through the engine's own actions
//! (`tide_core::actions`). Nothing here runs unless the listener pressed something.

use anyhow::{Context, Result};
use tide_core::actions::{self, PlaylistMetadataUpdate, PlaylistPosition, RootlistPosition};

use super::Client;

fn track_uris(ids: &[String]) -> Vec<String> {
    ids.iter().map(|id| format!("spotify:track:{id}")).collect()
}

fn playlist_uri(id: &str) -> String {
    format!("spotify:playlist:{id}")
}

impl Client {
    async fn user(&self) -> Result<String> {
        self.viewer.clone().context("Spotify didn't tell whose account this is")
    }

    pub async fn like(&self, id: &str, like: bool) -> Result<()> {
        let uris = track_uris(&[id.to_owned()]);
        if like { actions::like_tracks(&self.api, &uris).await } else { actions::unlike_tracks(&self.api, &uris).await }.map_err(Into::into)
    }

    pub async fn add_to_playlist(&self, playlist: &str, ids: &[String]) -> Result<()> {
        actions::add_to_playlist(&self.api, &playlist_uri(playlist), &track_uris(ids), PlaylistPosition::Bottom, None).await.map_err(Into::into)
    }

    /// `uid` names one place in the list: the same song twice has two.
    pub async fn remove_from_playlist(&self, playlist: &str, uid: &str) -> Result<()> {
        actions::remove_from_playlist(&self.api, &playlist_uri(playlist), &[uid.to_owned()]).await.map_err(Into::into)
    }

    pub async fn move_in_playlist(&self, playlist: &str, uid: &str, before: Option<&str>) -> Result<()> {
        let position = match before {
            Some(other) => PlaylistPosition::BeforeUid(other.to_owned()),
            None => PlaylistPosition::Bottom,
        };
        actions::move_playlist_items(&self.api, &playlist_uri(playlist), &[uid.to_owned()], position).await.map_err(Into::into)
    }

    /// A new playlist, in the library, with `ids` in it.
    pub async fn create_playlist(&self, name: &str, ids: &[String]) -> Result<()> {
        let user = self.user().await?;
        let uri = actions::create_playlist(&self.api, &user, name, RootlistPosition::Top).await?;
        let id = uri.rsplit(':').next().unwrap_or_default().to_owned();
        if !ids.is_empty() {
            self.add_to_playlist(&id, ids).await?;
        }
        Ok(())
    }

    pub async fn rename_playlist(&self, playlist: &str, name: &str) -> Result<()> {
        actions::update_playlist_metadata(&self.api, &playlist_uri(playlist), PlaylistMetadataUpdate { name: Some(name), description: None, clear_description: false })
            .await
            .map_err(Into::into)
    }

    /// Out of the library, which is what Spotify's own Delete does.
    pub async fn delete_playlist(&self, playlist: &str) -> Result<()> {
        let user = self.user().await?;
        actions::delete_playlist(&self.api, &user, &playlist_uri(playlist)).await.map_err(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn songs_and_lists_are_named_as_spotify_names_them() {
        assert_eq!(track_uris(&["x".to_owned()]), ["spotify:track:x"]);
        assert_eq!(playlist_uri("p"), "spotify:playlist:p");
    }
}
