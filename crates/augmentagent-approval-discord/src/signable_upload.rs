//! Keeping a PDF or Word file the owner attached so `augmentagent doc sign`
//! can sign that exact file (#1507). Shared by Discord and the app (#2878).

use std::path::Path;

use tracing::{info, warn};

/// Save `bytes` unchanged under `wiki_root` and mark them signable in
/// `state` (`augmentagent_docs::signing::state_root`). Returns the note that
/// tells the agent where the file is, or `None` when it is not signable: not
/// really a PDF or Word file, or over the signing size limit.
pub fn stage_signable_upload(
    wiki_root: &Path,
    state: &Path,
    filename: &str,
    bytes: &[u8],
) -> Option<String> {
    let path = match augmentagent_docs::signing::stage_owner_upload(wiki_root, state, filename, bytes) {
        Ok(path) => path,
        Err(e) => {
            warn!(file = %filename, "stage owner document for signing failed: {e:#}");
            return None;
        }
    };
    let shown = path.display();
    if path.extension().and_then(|e| e.to_str()) == Some("docx") {
        info!(file = %filename, path = %shown, "owner Word document staged for signing");
        return Some(format!(
            "original Word document saved unchanged at {shown}; to sign this exact file run `augmentagent doc sign-lines {shown}` then `augmentagent doc sign {shown} --out <new-signed.docx> --line <n>` (or --anchor-text \"<text of that line>\")",
        ));
    }
    info!(file = %filename, path = %shown, "owner PDF staged for signing");
    Some(format!(
        "original PDF saved unchanged at {shown}; to sign this exact file run `augmentagent doc sign-lines {shown}` then `augmentagent doc sign {shown} --out <new-signed.pdf> --page <n> --anchor-text \"<text under the line>\"`",
    ))
}
