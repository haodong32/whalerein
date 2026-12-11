//! Model catalogs and per-session model selection.

use super::*;

impl Core {
    /// Fetch current source catalog. Offline values are never served from cache.
    pub async fn list_models(&self, host_id: &str) -> CoreResult<ModelCatalog> {
        self.list_models_in(host_id, None).await
    }

    /// Fetch the model catalog for one explicit source instance.
    ///
    /// The selector is resolved before dispatch, so zero/several eligible
    /// instances, a named unavailable instance, a legacy contract and an
    /// unsupported capability all fail before any source call.
    pub async fn list_models_in(
        &self,
        host_id: &str,
        instance_id: Option<&str>,
    ) -> CoreResult<ModelCatalog> {
        let agent_id = self.required_agent(host_id, instance_id).await?;
        self.list_agent_models(host_id, agent_id).await
    }

    /// Read the catalog for the Agent that owns the selected session.
    pub async fn list_session_models(&self, key: &SessionKey) -> CoreResult<ModelCatalog> {
        let agent_id = self.required_session_agent(key).await?;
        self.list_agent_models(&key.host_id, agent_id).await
    }

    async fn list_agent_models(&self, host_id: &str, agent_id: String) -> CoreResult<ModelCatalog> {
        if !self
            .agent_capabilities(host_id, &agent_id)
            .await?
            .model_catalog
        {
            return Err(CoreError::Unsupported);
        }
        let response = self
            .query(
                host_id,
                RequestPayload {
                    payload: Some(whalerein_proto::request_payload::Payload::ListModels(
                        ListModels { agent_id },
                    )),
                },
            )
            .await?;
        match response.payload {
            Some(whalerein_proto::response_payload::Payload::ModelCatalog(catalog)) => {
                Ok(catalog.into())
            }
            _ => Err(CoreError::Internal(
                "unexpected model catalog response".into(),
            )),
        }
    }

    pub(super) async fn required_session_agent(&self, key: &SessionKey) -> CoreResult<String> {
        let agent_id = self.get_session(key).await?.instance_id;
        if agent_id.is_empty() {
            return Err(CoreError::ProtocolIncompatible);
        }
        Ok(agent_id)
    }

    async fn session_agent_capabilities(
        &self,
        key: &SessionKey,
    ) -> CoreResult<whalerein_proto::HostCapabilities> {
        let agent_id = self.required_session_agent(key).await?;
        self.agent_capabilities(&key.host_id, &agent_id).await
    }

    /// Fetch a passive source observation without activating the session.
    pub async fn read_session_model(&self, key: &SessionKey) -> CoreResult<SessionModel> {
        self.authorized_session(key)?;
        if !self.session_agent_capabilities(key).await?.model_read {
            return Err(CoreError::Unsupported);
        }
        let host = key.host_id.as_str();
        let session_id = key.session_id.as_str();
        let response = self
            .query(
                host,
                RequestPayload {
                    payload: Some(whalerein_proto::request_payload::Payload::ReadSessionModel(
                        whalerein_proto::ReadSessionModel {
                            session_id: session_id.to_owned(),
                        },
                    )),
                },
            )
            .await?;
        match response.payload {
            Some(whalerein_proto::response_payload::Payload::SessionModel(model)) => {
                Ok(model.into())
            }
            _ => Err(CoreError::Internal(
                "unexpected session model response".into(),
            )),
        }
    }

    /// Submit exactly one journaled source selection; no prompt is sent.
    pub async fn select_session_model(
        &self,
        key: &SessionKey,
        provider: &str,
        model: &str,
        effort: Option<&str>,
    ) -> CoreResult<CommandHandle> {
        self.select_session_model_in(key, provider, model, effort, None)
            .await
    }

    /// Select a session model through one explicit source instance.
    ///
    /// The existing per-session `model_selection` capability is still checked
    /// before submission; a catalog capability alone never grants the write.
    pub async fn select_session_model_in(
        &self,
        key: &SessionKey,
        provider: &str,
        model: &str,
        effort: Option<&str>,
        instance_id: Option<&str>,
    ) -> CoreResult<CommandHandle> {
        self.authorized_session(key)?;
        let host = key.host_id.as_str();
        let explicit_agent = match instance_id {
            Some(id) => Some(self.required_agent(host, Some(id)).await?),
            None => None,
        };
        let session_id = key.session_id.as_str();
        let response = self
            .query(
                host,
                RequestPayload {
                    payload: Some(whalerein_proto::request_payload::Payload::GetSession(
                        GetSession {
                            session_id: session_id.to_owned(),
                        },
                    )),
                },
            )
            .await?;
        let agent_id = match response.payload {
            Some(whalerein_proto::response_payload::Payload::SessionInfo(session))
                if session
                    .source_capabilities
                    .as_ref()
                    .is_some_and(|capabilities| capabilities.model_selection) =>
            {
                session.instance_id
            }
            Some(whalerein_proto::response_payload::Payload::SessionInfo(_)) => {
                return Err(CoreError::Unsupported);
            }
            _ => return Err(CoreError::Internal("unexpected session response".into())),
        };
        if agent_id.is_empty() {
            return Err(CoreError::ProtocolIncompatible);
        }
        if explicit_agent
            .as_ref()
            .is_some_and(|explicit| *explicit != agent_id)
        {
            return Err(CoreError::Conflict(
                "the selected Agent does not own this session".into(),
            ));
        }
        // Re-selecting the effective next model is a no-op: returning a
        // synthesized receipt here avoids journaling a second indistinguishable
        // pending command. A read failure is not proof of a mismatch, so it
        // falls through to the normal submission path.
        if let Ok(current) = self.read_session_model(key).await {
            let same = current.next.as_ref().is_some_and(|next| {
                next.provider == provider
                    && next.model == model
                    && next.effort.as_deref().unwrap_or("") == effort.unwrap_or("")
            });
            if same {
                return Ok(CommandHandle {
                    // No command identity is invented for a no-op.
                    request_id: String::new(),
                    command_id: String::new(),
                    status: OnlineStatus::Succeeded,
                    message_id: None,
                    delivery_id: None,
                    model_selection: Some(ModelSelectionReceipt {
                        selected: Some(ModelChoice {
                            provider: provider.to_owned(),
                            model: model.to_owned(),
                            effort: effort.map(str::to_owned),
                        }),
                        effect_scope: "session_and_source_default_attempt".into(),
                        default_persistence: "unconfirmed".into(),
                    }),
                    lifecycle_receipt: None,
                    question_receipt: None,
                });
            }
        }
        let handle = self
            .control(
                host,
                RequestPayload {
                    payload: Some(
                        whalerein_proto::request_payload::Payload::SelectSessionModel(
                            whalerein_proto::SelectSessionModel {
                                session_id: session_id.to_owned(),
                                provider: provider.to_owned(),
                                model: model.to_owned(),
                                effort: effort.map(str::to_owned),
                                instance_id: Some(agent_id),
                            },
                        ),
                    ),
                },
            )
            .await?;
        if handle.status != OnlineStatus::HostAccepted {
            return Ok(handle);
        }
        self.await_command_terminal(host, handle).await
    }

    // -----------------------------------------------------------------
    // Commands
    // -----------------------------------------------------------------
}
