use agent_core::AgentAttachment;
use base64::{
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD},
    Engine as _,
};

use crate::AgentError;

const MAX_IMAGE_BYTES: usize = 10 << 20;

pub fn normalize_attachments(
    attachments: &[AgentAttachment],
) -> Result<Vec<AgentAttachment>, AgentError> {
    attachments
        .iter()
        .enumerate()
        .map(|(index, attachment)| normalize_attachment(index, attachment))
        .collect()
}
fn normalize_attachment(
    index: usize,
    attachment: &AgentAttachment,
) -> Result<AgentAttachment, AgentError> {
    let kind = if attachment.kind.trim().is_empty() {
        "image"
    } else {
        attachment.kind.trim()
    };
    if !kind.eq_ignore_ascii_case("image") {
        return Err(AgentError::InvalidRun(format!(
            "attachments[{index}]: unsupported type {:?}",
            attachment.kind
        )));
    }
    let mut mime = attachment.mime_type.trim().to_lowercase();
    let mut encoded = attachment.data.trim().to_string();
    if let Some(rest) = encoded.strip_prefix("data:") {
        let (meta, data) = rest.split_once(',').ok_or_else(|| {
            AgentError::InvalidRun(format!("attachments[{index}]: invalid data URL"))
        })?;
        if mime.is_empty() {
            mime = meta
                .split_once(';')
                .map(|(mime, _)| mime)
                .unwrap_or(meta)
                .to_lowercase();
        }
        encoded = data.into();
    }
    encoded.retain(|character| !matches!(character, '\n' | '\r' | ' ' | '\t'));
    let decoded = STANDARD
        .decode(&encoded)
        .or_else(|_| STANDARD_NO_PAD.decode(&encoded))
        .map_err(|error| {
            AgentError::InvalidRun(format!("attachments[{index}]: invalid base64: {error}"))
        })?;
    if decoded.is_empty() {
        return Err(AgentError::InvalidRun(format!(
            "attachments[{index}]: empty image data"
        )));
    }
    if decoded.len() > MAX_IMAGE_BYTES {
        return Err(AgentError::InvalidRun(format!(
            "attachments[{index}]: image exceeds {MAX_IMAGE_BYTES} bytes"
        )));
    }
    if mime == "image/jpg" {
        mime = "image/jpeg".into();
    }
    if mime.is_empty() {
        mime = "image/png".into();
    }
    if !matches!(
        mime.as_str(),
        "image/png" | "image/jpeg" | "image/webp" | "image/gif"
    ) {
        return Err(AgentError::InvalidRun(format!(
            "attachments[{index}]: unsupported mime type {mime:?}"
        )));
    }
    Ok(AgentAttachment {
        kind: "image".into(),
        name: attachment.name.clone(),
        mime_type: mime,
        data: STANDARD.encode(decoded),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_data_urls_and_rejects_invalid_attachments() {
        let attachments = normalize_attachments(&[AgentAttachment {
            data: "data:image/jpg;base64,aGk=".into(),
            ..Default::default()
        }])
        .unwrap();
        assert_eq!(attachments[0].mime_type, "image/jpeg");
        assert_eq!(attachments[0].data, "aGk=");
        assert!(normalize_attachments(&[AgentAttachment {
            kind: "file".into(),
            data: "aGk=".into(),
            ..Default::default()
        }])
        .is_err());
        assert!(normalize_attachments(&[AgentAttachment {
            data: "not-base64".into(),
            ..Default::default()
        }])
        .is_err());
    }
}
