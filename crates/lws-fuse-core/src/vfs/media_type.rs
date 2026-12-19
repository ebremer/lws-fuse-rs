//! The media types of new files.

/// What a file holds, going by the extension of its name.
pub(super) fn guess(name: &str) -> &'static str {
    let extension = name.rsplit_once('.').map_or("", |(_, extension)| extension);
    match extension.to_ascii_lowercase().as_str() {
        // RDF, which an LWS storage may do more with
        "jsonld" => "application/ld+json",
        "n3" => "text/n3",
        "nq" => "application/n-quads",
        "nt" => "application/n-triples",
        "owl" | "rdf" => "application/rdf+xml",
        "trig" => "application/trig",
        "ttl" => "text/turtle",
        // text
        "css" => "text/css",
        "csv" => "text/csv",
        "htm" | "html" => "text/html",
        "js" | "mjs" => "text/javascript",
        "json" => "application/json",
        "md" => "text/markdown",
        "log" | "text" | "txt" => "text/plain",
        "tsv" => "text/tab-separated-values",
        "xml" => "application/xml",
        "yaml" | "yml" => "application/yaml",
        // documents
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "odt" => "application/vnd.oasis.opendocument.text",
        "pdf" => "application/pdf",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        // images, sound and video
        "bmp" => "image/bmp",
        "gif" => "image/gif",
        "jpeg" | "jpg" => "image/jpeg",
        "mp3" => "audio/mpeg",
        "mp4" => "video/mp4",
        "png" => "image/png",
        "svg" => "image/svg+xml",
        "tif" | "tiff" => "image/tiff",
        "wav" => "audio/wav",
        "webp" => "image/webp",
        // archives
        "gz" => "application/gzip",
        "zip" => "application/zip",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_extension_tells_the_type() {
        for (name, expected) in [
            ("data.ttl", "text/turtle"),
            ("Photo.JPG", "image/jpeg"),
            ("archive.tar.gz", "application/gzip"),
            ("README", "application/octet-stream"),
            ("txt", "application/octet-stream"),
            ("odd.", "application/octet-stream"),
            (".md", "text/markdown"),
        ] {
            assert_eq!(guess(name), expected, "{name}");
        }
    }
}
