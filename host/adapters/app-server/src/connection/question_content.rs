use super::*;
use whalerein_hub::question::{NativeQuestionContent, NativeQuestionItem, QUESTION_DETAIL_BYTES};

const CHUNK_BYTES: usize = 4 * 1024 * 1024;
// A single UTF-8 byte may expand to a six-byte JSON escape, before field names.
const MAX_SERIALIZED_BYTES: usize = 8 * QUESTION_DETAIL_BYTES;

#[derive(Deserialize)]
struct QuestionContentChunk {
    offset: usize,
    serialized_bytes: usize,
    data_base64: String,
}

impl AppServerConnection {
    pub(super) async fn read_question_content(
        &self,
        batch: &NativeQuestionBatch,
        content: NativeQuestionContent,
    ) -> Result<Vec<NativeQuestionItem>, AdapterError> {
        if content.minimum_wire_bytes > QUESTION_DETAIL_BYTES
            || content.serialized_bytes > MAX_SERIALIZED_BYTES
        {
            return Err(AdapterError::ResponseTooLarge);
        }
        let invalid = || AdapterError::Protocol("invalid App Server question content".into());
        let mut detail = Vec::new();
        while detail.len() < content.serialized_bytes {
            let offset = detail.len();
            let chunk: QuestionContentChunk = self
                .call(
                    "question.content",
                    json!({
                        "session_id": batch.session.0,
                        "question_id": batch.native_id,
                        "guard": batch.native_guard,
                        "offset": offset,
                    }),
                )
                .await?;
            let expected = (content.serialized_bytes - offset).min(CHUNK_BYTES);
            if chunk.offset != offset || chunk.serialized_bytes != content.serialized_bytes {
                return Err(invalid());
            }
            let bytes = STANDARD.decode(chunk.data_base64).map_err(|_| invalid())?;
            if bytes.is_empty() || bytes.len() > expected {
                return Err(invalid());
            }
            detail.extend(bytes);
        }
        serde_json::from_slice(&detail).map_err(|_| invalid())
    }
}
