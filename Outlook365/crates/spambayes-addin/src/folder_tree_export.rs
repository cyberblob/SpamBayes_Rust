//! Export the Outlook folder hierarchy to a JSON file for the Manager.
//!
//! The Manager GUI (`spambayes_manager.exe`) is always a 64-bit process, but
//! 32-bit Outlook only installs 32-bit MAPI. A 64-bit process then cannot
//! log on to MAPI, so the Manager's folder browser would be empty. The add-in
//! DLL runs inside Outlook with a working MAPI session, so it writes the
//! folder tree to a file and passes the path to the Manager via
//! `--folder-tree <path>`.
//!
//! JSON shape (one object per store, nested children):
//! `[{"name": "...", "store_id": "hex", "entry_id": "hex", "children": [...]}]`

use std::path::Path;

use serde_json::{json, Value};
use spambayes_mapi::store::FolderTreeNode;
use spambayes_mapi::{MapiSessionImpl, MessageStoreOps};

/// Command-line flag the Manager accepts for a pre-exported folder tree.
pub const FOLDER_TREE_ARG: &str = "--folder-tree";

/// File name of the exported tree inside the SpamBayes data directory.
pub const FOLDER_TREE_FILE: &str = "folder_tree.json";

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn node_to_json(node: &FolderTreeNode) -> Value {
    json!({
        "name": node.name,
        "store_id": node.store_id_hex,
        "entry_id": node.entry_id_hex,
        "children": node.children.iter().map(node_to_json).collect::<Vec<_>>(),
    })
}

fn count_nodes(nodes: &[FolderTreeNode]) -> usize {
    nodes.iter().map(|n| 1 + count_nodes(&n.children)).sum()
}

/// Walk every store in the session and write the folder tree to `path`.
///
/// Returns `(store_count, folder_count)` on success. Stores that cannot be
/// opened or read are skipped, matching `MapiFolderProvider::load`.
///
/// # Errors
///
/// Returns a description if stores cannot be enumerated, no store could be
/// read, or the file cannot be written.
pub fn export_folder_tree(
    session: &mut MapiSessionImpl,
    path: &Path,
) -> Result<(usize, usize), String> {
    let stores = session
        .enumerate_stores()
        .map_err(|e| format!("enumerate_stores failed: {e}"))?;

    let mut out: Vec<Value> = Vec::new();
    let mut folder_count = 0usize;

    for store_info in &stores {
        let store_ptr = match session.open_store(&store_info.entry_id) {
            Ok(p) => p,
            Err(e) => {
                log::warn!("folder_tree_export: skipping store '{}': {e}", store_info.display_name);
                continue;
            }
        };
        // SAFETY: store_ptr is owned and cached by the session; MessageStoreOps
        // does not release it on drop.
        let ops = unsafe { MessageStoreOps::new(store_ptr, store_info.entry_id.clone()) };
        let children = match ops.get_folder_hierarchy() {
            Ok(nodes) => nodes,
            Err(e) => {
                log::warn!(
                    "folder_tree_export: skipping store '{}': cannot read folders: {e}",
                    store_info.display_name
                );
                continue;
            }
        };
        let root_entry_id = ops
            .get_root_folder()
            .map(|r| hex_encode(&r.entry_id))
            .unwrap_or_default();

        folder_count += 1 + count_nodes(&children);
        out.push(json!({
            "name": store_info.display_name,
            "store_id": hex_encode(&store_info.entry_id),
            "entry_id": root_entry_id,
            "children": children.iter().map(node_to_json).collect::<Vec<_>>(),
        }));
    }

    if out.is_empty() {
        return Err("no mailboxes could be read".to_string());
    }

    let store_count = out.len();
    let text = serde_json::to_string(&Value::Array(out))
        .map_err(|e| format!("serialize failed: {e}"))?;
    std::fs::write(path, text).map_err(|e| format!("write {} failed: {e}", path.display()))?;
    Ok((store_count, folder_count))
}
