use std::path::Path;

/// The `file:` URL of an existing file.
pub fn file_url(path: impl AsRef<Path>) -> String {
    let path = std::fs::canonicalize(path).unwrap();
    let path = path.to_str().unwrap();
    // Windows answers `\\?\C:\dir\file`; its URL is `file:///C:/dir/file`.
    match path.strip_prefix(r"\\?\") {
        Some(path) => format!("file:///{}", path.replace('\\', "/")),
        None => format!("file://{path}"),
    }
}
