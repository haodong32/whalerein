//! Encode passive question views and durable answer receipts.

mod cursor;

use super::*;
use crate::question::{
    BatchAnswer, BatchAnswerItem, NativeQuestionBatch, NativeQuestionPhase, QuestionAnswerPhase,
    QuestionCommandReceipt,
};
use crate::router::{question_guard, RoutedQuestionInventory};
use whalerein_proto::{
    QuestionBatch, QuestionItem, QuestionPage, QuestionPhase, QuestionReceipt, QuestionStamp,
};

const QUESTION_PAGE_CONTENT_BYTES: usize = 32 * 1024;

impl HostRouter {
    pub(super) fn cancel_question_answer(
        &self,
        device: &DeviceId,
        request: whalerein_proto::CancelQuestionAnswer,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        let session = parse_session(request.session_id)?;
        if request.command_id.is_empty() || request.command_id.len() > 128 {
            return Err((
                ErrorCode::InvalidArgument,
                "invalid question command id".into(),
            ));
        }
        let cancellation_requested = self
            .hub
            .cancel_question_answer(device, &session, &request.command_id)
            .map_err(hub_error)?;
        Ok(ResponsePayload {
            payload: Some(response_payload::Payload::QuestionCancelReceipt(
                whalerein_proto::QuestionCancelReceipt {
                    cancellation_requested,
                },
            )),
            ..Default::default()
        })
    }

    pub(super) async fn list_questions(
        &self,
        device: &DeviceId,
        request: whalerein_proto::ListQuestions,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        let session = parse_session(request.session_id)?;
        let page = if let Some(view) = self
            .hub
            .read_question_inventory(device, &session)
            .await
            .map_err(hub_error)?
        {
            native_page(&self.hub, device, &self.identity, view, &request.cursor).await?
        } else {
            if !request.cursor.is_empty() {
                return Err(cursor::invalid());
            }
            let stamp = question_stamp(session.as_str());
            let batches = self
                .hub
                .questions(device, Some(&session))
                .map_err(hub_error)?
                .into_iter()
                .map(|question| question_batch(question, &stamp))
                .collect();
            QuestionPage {
                batches,
                stamp: Some(stamp),
                complete: true,
                ..Default::default()
            }
        };
        Ok(ResponsePayload {
            payload: Some(response_payload::Payload::QuestionPage(page)),
            ..Default::default()
        })
    }

    pub(super) async fn question_descriptor(
        &self,
        device: &DeviceId,
        session: &PublicSessionId,
    ) -> whalerein_proto::QuestionDescriptor {
        question_descriptor_for(&self.hub, device, session).await
    }

    pub(super) async fn get_question(
        &self,
        device: &DeviceId,
        request: whalerein_proto::GetQuestion,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        let session = parse_session(request.session_id)?;
        let id = PublicQuestionId::from_hex(&request.batch_id)
            .map_err(|_| (ErrorCode::InvalidArgument, "invalid question id".into()))?;
        let unavailable = || (ErrorCode::NotFound, "question not found".into());
        let batch = if let Some(view) = self
            .hub
            .read_question_inventory(device, &session)
            .await
            .map_err(hub_error)?
        {
            let source = view
                .inventory
                .batches
                .iter()
                .find(|item| view.batch_id(item) == id)
                .ok_or_else(unavailable)?;
            let questions = self
                .hub
                .read_question_content(device, &view, source)
                .await
                .map_err(hub_error)?;
            native_batch(&view, source, id, questions)
        } else {
            let question = self.hub.question(device, &id).map_err(hub_error)?;
            if question.session != session {
                return Err(unavailable());
            }
            question_batch(question, &question_stamp(session.as_str()))
        };
        Ok(ResponsePayload {
            payload: Some(response_payload::Payload::QuestionBatch(batch)),
            ..Default::default()
        })
    }
}

async fn native_page(
    hub: &Hub,
    device: &DeviceId,
    identity: &HostIdentity,
    view: RoutedQuestionInventory,
    continuation: &str,
) -> Result<QuestionPage, (ErrorCode, String)> {
    let scope = view.cursor_scope();
    let mut delivered = cursor::Delivered::open(identity, &scope, continuation)?;
    let mut page = QuestionPage {
        complete: true,
        ..Default::default()
    };
    let mut size = 0;
    for source in &view.inventory.batches {
        let id = view.batch_id(source);
        let mut key = [0; 16];
        hex::decode_to_slice(id.as_str(), &mut key).expect("valid public question id");
        if delivered.contains(&key) {
            continue;
        }
        if size >= QUESTION_PAGE_CONTENT_BYTES {
            page.next_cursor = delivered.seal(identity, &scope)?;
            page.complete = false;
            break;
        }
        let questions = hub
            .read_question_content(device, &view, source)
            .await
            .map_err(hub_error)?;
        let batch = native_batch(&view, source, id, questions);
        let encoded = prost::encoding::message::encoded_len(1, &batch);
        // Keep batches whole. A batch larger than the target gets its own page.
        if size > 0 && size + encoded > QUESTION_PAGE_CONTENT_BYTES {
            page.next_cursor = delivered.seal(identity, &scope)?;
            page.complete = false;
            break;
        }
        delivered.insert(key);
        page.batches.push(batch);
        size += encoded;
    }
    page.stamp = Some(native_stamp(view.inventory.stamp));
    Ok(page)
}

fn native_stamp(stamp: crate::question::QuestionInventoryStamp) -> QuestionStamp {
    QuestionStamp {
        observation_epoch: stamp.observation_epoch,
        revision: stamp.revision,
    }
}

pub(super) fn parse_answer(
    answer: whalerein_proto::AnswerQuestion,
) -> Result<BatchAnswer, (ErrorCode, String)> {
    let invalid = || (ErrorCode::InvalidArgument, "invalid question answer".into());
    let batch_id = PublicQuestionId::from_hex(&answer.batch_id).map_err(|_| invalid())?;
    let phase = match QuestionPhase::try_from(answer.expected_phase) {
        Ok(QuestionPhase::QuestionOpen) => NativeQuestionPhase::Open,
        Ok(QuestionPhase::QuestionContinued) => NativeQuestionPhase::Continued,
        _ => return Err(invalid()),
    };
    if answer.source_epoch.is_empty() || answer.expected_digest.len() != 32 {
        return Err(invalid());
    }
    Ok(BatchAnswer {
        batch_id,
        source_epoch: answer.source_epoch,
        version: answer.expected_version,
        digest: answer.expected_digest,
        phase,
        answers: answer
            .answers
            .into_iter()
            .map(|item| BatchAnswerItem {
                id: item.id,
                selected: item.selected,
                custom: item.custom,
            })
            .collect(),
    })
}

pub(super) fn parse_cancel(
    cancel: whalerein_proto::CancelQuestion,
) -> Result<crate::question::BatchCancel, (ErrorCode, String)> {
    let invalid = || (ErrorCode::InvalidArgument, "invalid question cancel".into());
    let batch_id = PublicQuestionId::from_hex(&cancel.batch_id).map_err(|_| invalid())?;
    if cancel.source_epoch.is_empty() || cancel.expected_digest.len() != 32 {
        return Err(invalid());
    }
    Ok(crate::question::BatchCancel {
        batch_id,
        source_epoch: cancel.source_epoch,
        version: cancel.expected_version,
        digest: cancel.expected_digest,
    })
}

pub(super) fn receipt_payload(result: &serde_json::Value) -> Option<ResponsePayload> {
    let receipt: QuestionCommandReceipt = serde_json::from_value(result.clone()).ok()?;
    let phase = match receipt.phase {
        QuestionAnswerPhase::Settled => QuestionPhase::QuestionSettled,
        QuestionAnswerPhase::ReplyQueued => QuestionPhase::QuestionReplyQueued,
    };
    Some(ResponsePayload {
        payload: Some(response_payload::Payload::QuestionReceipt(
            QuestionReceipt {
                batch_id: receipt.batch_id.as_str().to_owned(),
                phase: phase as i32,
            },
        )),
        ..Default::default()
    })
}

fn native_batch(
    view: &RoutedQuestionInventory,
    batch: &NativeQuestionBatch,
    id: PublicQuestionId,
    questions: Option<Vec<QuestionItem>>,
) -> QuestionBatch {
    let phase = match batch.phase {
        NativeQuestionPhase::Open => QuestionPhase::QuestionOpen,
        NativeQuestionPhase::Continued => QuestionPhase::QuestionContinued,
        NativeQuestionPhase::ReplyQueued => QuestionPhase::QuestionReplyQueued,
    };
    QuestionBatch {
        session_id: view.public_session().as_str().to_owned(),
        batch_id: id.as_str().to_owned(),
        source_epoch: batch.source_epoch.clone(),
        version: batch.version,
        digest: question_guard(batch),
        phase: phase as i32,
        answerable: batch.answerable && questions.is_some(),
        content_unavailable: questions.is_none(),
        questions: questions.unwrap_or_default(),
    }
}

pub(super) async fn question_descriptor_for(
    hub: &crate::Hub,
    device: &DeviceId,
    session: &PublicSessionId,
) -> whalerein_proto::QuestionDescriptor {
    use whalerein_proto::{QuestionAvailability, QuestionDescriptor};
    match hub.read_question_inventory(device, session).await {
        Ok(view) => {
            let stamp = view.map_or_else(
                || question_stamp(session.as_str()),
                |view| native_stamp(view.inventory.stamp),
            );
            QuestionDescriptor {
                availability: QuestionAvailability::Available as i32,
                stamp: Some(stamp),
                ..Default::default()
            }
        }
        Err(HubError::Unsupported) => QuestionDescriptor {
            availability: QuestionAvailability::Unsupported as i32,
            unavailable_code: "unsupported_capability".into(),
            stamp: None,
        },
        Err(_) => QuestionDescriptor {
            availability: QuestionAvailability::Unavailable as i32,
            unavailable_code: "questions_unavailable".into(),
            stamp: None,
        },
    }
}
