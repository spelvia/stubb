//! A user message → the content blocks of a `session/prompt`.

use std::path::Path;

use agent_client_protocol::v1::schema as wire;
use base64::Engine as _;

use crate::{Error, Result, turn};

/// The largest file whose contents go into the prompt; larger ones are
/// linked, for the agent to read what it needs.
const MAX_EMBEDDED_BYTES: u64 = 256 * 1024;

/// Attachments first, then the text.
pub(super) async fn blocks(
    input: &turn::Input,
    accepts: &wire::PromptCapabilities,
) -> Result<Vec<wire::ContentBlock>> {
    let unsupported = |operation| Err(Error::Unsupported { operation });
    if !input.images.is_empty() && !accepts.image {
        return unsupported("image_input");
    }
    if !input.audio.is_empty() && !accepts.audio {
        return unsupported("audio_input");
    }
    let mut blocks = Vec::new();
    for image in &input.images {
        blocks.push(wire::ContentBlock::Image(wire::ImageContent::new(
            image.base64().await?,
            image.mime_type.clone(),
        )));
    }
    for audio in &input.audio {
        let bytes = tokio::fs::read(&audio.path)
            .await
            .map_err(unreadable(&audio.path))?;
        blocks.push(wire::ContentBlock::Audio(wire::AudioContent::new(
            base64::engine::general_purpose::STANDARD.encode(bytes),
            audio.mime_type.clone(),
        )));
    }
    for file in &input.files {
        blocks.push(file_block(file, accepts.embedded_context).await?);
    }
    blocks.push(wire::ContentBlock::Text(wire::TextContent::new(
        input.text.clone(),
    )));
    Ok(blocks)
}

fn unreadable(path: &Path) -> impl FnOnce(std::io::Error) -> Error + '_ {
    |source| Error::FileUnreadable {
        path: path.to_owned(),
        source,
    }
}

async fn file_block(file: &turn::File, embed: bool) -> Result<wire::ContentBlock> {
    let metadata = tokio::fs::metadata(&file.path)
        .await
        .map_err(unreadable(&file.path))?;
    let uri = file_uri(&file.path);
    if embed && metadata.is_file() && metadata.len() <= MAX_EMBEDDED_BYTES {
        let bytes = tokio::fs::read(&file.path)
            .await
            .map_err(unreadable(&file.path))?;
        let resource = match String::from_utf8(bytes) {
            Ok(text) => wire::EmbeddedResourceResource::TextResourceContents(
                wire::TextResourceContents::new(text, uri).mime_type(file.mime_type.clone()),
            ),
            Err(error) => wire::EmbeddedResourceResource::BlobResourceContents(
                wire::BlobResourceContents::new(
                    base64::engine::general_purpose::STANDARD.encode(error.as_bytes()),
                    uri,
                )
                .mime_type(file.mime_type.clone()),
            ),
        };
        return Ok(wire::ContentBlock::Resource(wire::EmbeddedResource::new(
            resource,
        )));
    }
    let name = file.path.file_name().map_or_else(
        || file.path.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    );
    let mut link = wire::ResourceLink::new(name, uri).mime_type(file.mime_type.clone());
    if metadata.is_file() {
        link = link.size(i64::try_from(metadata.len()).ok());
    }
    Ok(wire::ContentBlock::ResourceLink(link))
}

/// `path` as a `file://` URI.
fn file_uri(path: &Path) -> String {
    use std::fmt::Write as _;
    let path = path.to_string_lossy();
    #[cfg(windows)]
    let path = path.replace('\\', "/");
    let mut uri = String::from("file://");
    if !path.starts_with('/') {
        uri.push('/');
    }
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~:".contains(&byte) {
            uri.push(char::from(byte));
        } else {
            let _ = write!(uri, "%{byte:02X}");
        }
    }
    uri
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_escaped_in_uris() {
        assert_eq!(
            file_uri(Path::new("/tmp/a b#é.txt")),
            "file:///tmp/a%20b%23%C3%A9.txt"
        );
    }

    #[tokio::test]
    async fn files_are_embedded_or_linked() {
        let path = std::env::temp_dir().join(format!("stubb-acp-file-{}.txt", std::process::id()));
        std::fs::write(&path, "hello").unwrap();
        let file = turn::File::new(&path).with_mime_type("text/plain");
        let block = |embed| {
            let file = file.clone();
            async move { serde_json::to_value(file_block(&file, embed).await.unwrap()).unwrap() }
        };
        let embedded = block(true).await;
        assert_eq!(embedded["type"], "resource");
        assert_eq!(embedded["resource"]["text"], "hello");
        let linked = block(false).await;
        assert_eq!(linked["type"], "resource_link");
        assert_eq!(linked["size"], 5);
        std::fs::write(&path, [0xff, 0xfe]).unwrap();
        assert_eq!(block(true).await["resource"]["blob"], "//4=");
        std::fs::write(&path, vec![b'a'; 300 * 1024]).unwrap();
        assert_eq!(block(true).await["type"], "resource_link");
        std::fs::remove_file(&path).unwrap();
        let missing = file_block(&file, true).await.unwrap_err();
        assert_eq!(missing.code(), "file_unreadable");
    }
}
