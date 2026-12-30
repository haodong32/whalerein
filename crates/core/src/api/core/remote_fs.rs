//! Remote filesystem and composer command catalog queries.
//!
//! Additive Phase 2 wire families: `ListDirectory` (`380`),
//! `SearchWorkspaceFiles` (`381`), `CreateDirectory` (`382`) and
//! `ListComposerCommands` (`400`). All four are direct queries; the Host
//! enforces its own bounds and returns typed error codes.

use whalerein_proto::{
    CreateDirectory, ListComposerCommands, ListDirectory, RemoteDirectoryFilter, RequestPayload,
    SearchWorkspaceFiles,
};

use super::*;
use crate::api::{ComposerCommandInfo, DirectoryPage, RemoteFsCapabilities, WorkspaceSearchPage};

impl Core {
    fn directory_filter_wire() -> i32 {
        // Core always asks for every entry and filters locally, so toggling a
        // picker filter costs no round trip.
        RemoteDirectoryFilter::All as i32
    }

    /// Read one Host directory.
    ///
    /// An empty `path` resolves to the Host `$HOME`. `include_hidden` asks the
    /// Host to include leading-dot entries; the projection keeps the hidden
    /// marker so the shell decides how to render them.
    pub async fn list_directory(
        &self,
        host_id: &str,
        path: &str,
        include_hidden: bool,
        limit: u32,
        cursor: Option<&str>,
    ) -> CoreResult<DirectoryPage> {
        let response = self
            .query(
                host_id,
                RequestPayload {
                    payload: Some(whalerein_proto::request_payload::Payload::ListDirectory(
                        ListDirectory {
                            path: path.to_owned(),
                            include_hidden,
                            filter: Self::directory_filter_wire(),
                            limit,
                            cursor: cursor.map(str::to_owned),
                        },
                    )),
                },
            )
            .await?;
        match response.payload {
            Some(whalerein_proto::response_payload::Payload::DirectoryListing(listing)) => {
                Ok(DirectoryPage::from(listing))
            }
            _ => Err(CoreError::ProtocolIncompatible),
        }
    }

    /// Search one workspace root for files matching `query`.
    ///
    /// The Host prunes noisy directories, never follows symlinked directories
    /// and enforces both an entry and a visit budget.
    pub async fn search_workspace_files(
        &self,
        host_id: &str,
        root_path: &str,
        query: &str,
        limit: u32,
    ) -> CoreResult<WorkspaceSearchPage> {
        let response = self
            .query(
                host_id,
                RequestPayload {
                    payload: Some(
                        whalerein_proto::request_payload::Payload::SearchWorkspaceFiles(
                            SearchWorkspaceFiles {
                                root_path: root_path.to_owned(),
                                query: query.to_owned(),
                                limit,
                                include_hidden: false,
                            },
                        ),
                    ),
                },
            )
            .await?;
        match response.payload {
            Some(whalerein_proto::response_payload::Payload::WorkspaceSearchResult(result)) => {
                Ok(WorkspaceSearchPage::from(result))
            }
            _ => Err(CoreError::ProtocolIncompatible),
        }
    }

    /// Create one directory below `parent_path` and return its canonical path.
    pub async fn create_directory(
        &self,
        host_id: &str,
        parent_path: &str,
        name: &str,
    ) -> CoreResult<String> {
        let response = self
            .query(
                host_id,
                RequestPayload {
                    payload: Some(whalerein_proto::request_payload::Payload::CreateDirectory(
                        CreateDirectory {
                            parent_path: parent_path.to_owned(),
                            name: name.to_owned(),
                        },
                    )),
                },
            )
            .await?;
        match response.payload {
            Some(whalerein_proto::response_payload::Payload::CreateDirectoryResult(result)) => {
                Ok(result.canonical_path)
            }
            _ => Err(CoreError::ProtocolIncompatible),
        }
    }

    /// Read the `/` command and skill catalog of the Agent owning one session.
    pub async fn composer_commands(
        &self,
        key: &SessionKey,
    ) -> CoreResult<Vec<ComposerCommandInfo>> {
        self.ensure_authorized_host(&key.host_id)?;
        // The catalog belongs to the Agent that owns the session; a Host with
        // one eligible Agent resolves without a session summary read.
        let instance_id = self.get_session(key).await?.instance_id;
        let agent_id = if instance_id.trim().is_empty() {
            self.required_agent(&key.host_id, None).await?
        } else {
            instance_id
        };
        let response = self
            .query(
                &key.host_id,
                RequestPayload {
                    payload: Some(
                        whalerein_proto::request_payload::Payload::ListComposerCommands(
                            ListComposerCommands {
                                agent_id,
                                session_id: key.session_id.clone(),
                            },
                        ),
                    ),
                },
            )
            .await?;
        match response.payload {
            Some(whalerein_proto::response_payload::Payload::ComposerCommandCatalog(catalog)) => {
                Ok(catalog.entries.into_iter().map(Into::into).collect())
            }
            _ => Err(CoreError::ProtocolIncompatible),
        }
    }

    /// Read the Host-level remote filesystem capabilities.
    ///
    /// `remote_fs_browse` and `remote_fs_mkdir` are served by the Host itself
    /// rather than a specific Agent, so on a multi-Agent Host (e.g. DSH +
    /// OpenCode) any eligible Agent suffices for the `GetHostCapabilities`
    /// query.
    pub async fn remote_fs_capabilities(&self, host_id: &str) -> CoreResult<RemoteFsCapabilities> {
        let catalog = self.list_sources(host_id).await?;
        let agent_id = catalog
            .instances
            .iter()
            .find(|instance| instance.eligible())
            .or_else(|| catalog.instances.first())
            .map(|instance| instance.agent_id.as_str())
            .unwrap_or("");
        let capabilities = self.agent_capabilities(host_id, agent_id).await?;
        Ok(RemoteFsCapabilities::from(&capabilities))
    }
}
