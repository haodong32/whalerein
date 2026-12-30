use std::fs::File;
use std::io::Read;
use std::path::Path;

use super::{CoreError, CoreResult};

const MAX_IMAGES: usize = 4;
const MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024;

/// An image to send with a message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MessageImage {
    pub media_type: String,
    pub name: String,
    pub data: Vec<u8>,
}

impl From<&MessageImage> for whalerein_proto::ImageInput {
    fn from(image: &MessageImage) -> Self {
        Self {
            media_type: image.media_type.clone(),
            name: image.name.clone(),
            data: image.data.clone(),
        }
    }
}

/// Read up to four PNG, JPEG, WebP or GIF images with an 8 MiB combined budget.
/// Each read stops at the remaining budget plus one byte.
pub fn load_message_images(paths: &[impl AsRef<Path>]) -> CoreResult<Vec<MessageImage>> {
    check_count(paths.len())?;
    let mut images = Vec::with_capacity(paths.len());
    let mut remaining = MAX_IMAGE_BYTES;
    for path in paths {
        let path = path.as_ref();
        let media_type = match path
            .extension()
            .and_then(|extension| extension.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("png") => "image/png",
            Some("jpg" | "jpeg") => "image/jpeg",
            Some("webp") => "image/webp",
            Some("gif") => "image/gif",
            _ => {
                return Err(CoreError::InvalidInput(
                    "image must be png, jpeg, webp or gif".into(),
                ))
            }
        };
        let mut data = Vec::new();
        File::open(path)
            .and_then(|file| file.take(remaining as u64 + 1).read_to_end(&mut data))
            .map_err(|error| CoreError::InvalidInput(format!("cannot read image: {error}")))?;
        remaining = remaining.checked_sub(data.len()).ok_or_else(size_error)?;
        images.push(MessageImage {
            media_type: media_type.into(),
            name: path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("image")
                .into(),
            data,
        });
    }
    validate_message_images(&images)?;
    Ok(images)
}

pub(super) fn validate_message_images(images: &[MessageImage]) -> CoreResult<()> {
    check_count(images.len())?;
    let mut remaining = MAX_IMAGE_BYTES;
    for image in images {
        if !image.media_type.starts_with("image/") || image.data.is_empty() {
            return Err(CoreError::InvalidInput("invalid image attachment".into()));
        }
        remaining = remaining
            .checked_sub(image.data.len())
            .ok_or_else(size_error)?;
    }
    Ok(())
}

/// Validate an attachment-prompt image set.
///
/// The unified composer bound is five images of at most 4 MiB each with an
/// 8 MiB combined budget (the transport-safe envelope). The legacy CLI image
/// path keeps its own tighter helper above.
pub(super) fn validate_message_images_extended(images: &[MessageImage]) -> CoreResult<()> {
    if images.len() > crate::api::MAX_ATTACHMENT_IMAGES {
        return Err(CoreError::InvalidInput(
            "at most five images may be attached".into(),
        ));
    }
    let mut remaining = crate::api::MAX_ATTACHMENT_IMAGE_TOTAL_BYTES;
    for image in images {
        if !image.media_type.starts_with("image/") || image.data.is_empty() {
            return Err(CoreError::InvalidInput("invalid image attachment".into()));
        }
        if image.data.len() as u64 > crate::api::MAX_ATTACHMENT_IMAGE_BYTES {
            return Err(CoreError::InvalidInput(
                "an image exceeds the 4 MiB bound".into(),
            ));
        }
        remaining = remaining
            .checked_sub(image.data.len() as u64)
            .ok_or_else(|| {
                CoreError::InvalidInput("image attachments exceed the 8 MiB budget".into())
            })?;
    }
    Ok(())
}

fn check_count(len: usize) -> CoreResult<()> {
    if len > MAX_IMAGES {
        return Err(CoreError::InvalidInput(
            "at most four images may be attached".into(),
        ));
    }
    Ok(())
}

fn size_error() -> CoreError {
    CoreError::InvalidInput("image attachments exceed the 8 MiB budget".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn total_image_budget_applies_across_files() {
        let directory = tempfile::tempdir().unwrap();
        let first = directory.path().join("first.PNG");
        let second = directory.path().join("second.jpeg");
        File::create(&first)
            .unwrap()
            .set_len(MAX_IMAGE_BYTES as u64)
            .unwrap();
        std::fs::write(&second, b"fixture").unwrap();
        let image = load_message_images(&[&first]).unwrap().pop().unwrap();
        assert_eq!(image.name, "first.PNG");
        assert_eq!(image.media_type, "image/png");
        assert_eq!(image.data.len(), MAX_IMAGE_BYTES);
        assert_eq!(
            load_message_images(&[&first, &second])
                .unwrap_err()
                .to_string(),
            size_error().to_string()
        );
    }
}
