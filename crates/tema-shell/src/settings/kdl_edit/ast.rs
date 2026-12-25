use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use kdl::{KdlDocument, KdlEntry, KdlIdentifier, KdlNode, KdlNodeFormat, KdlValue};

use super::SettingsEditError;

const MAX_SYMLINK_HOPS: usize = 40;
pub(super) static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn resolve_write_target(path: &Path) -> Result<PathBuf, SettingsEditError> {
    let mut current = path.to_path_buf();
    for _ in 0..MAX_SYMLINK_HOPS {
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let link = fs::read_link(&current)
                    .map_err(|source| SettingsEditError::Io { path: current.clone(), source })?;
                current = if link.is_absolute() {
                    link
                } else {
                    current
                        .parent()
                        .unwrap_or_else(|| Path::new("."))
                        .join(link)
                };
            }
            Ok(_) => return Ok(current),
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(current),
            Err(source) => return Err(SettingsEditError::Io { path: current, source }),
        }
    }

    Err(SettingsEditError::Io {
        path: current,
        source: std::io::Error::new(ErrorKind::InvalidInput, "too many levels of symbolic links"),
    })
}

pub fn write_atomic_preserving_symlink(
    path: &Path,
    contents: &str,
) -> Result<PathBuf, SettingsEditError> {
    let target = resolve_write_target(path)?;
    let file_name = target.file_name().ok_or_else(|| SettingsEditError::Io {
        path: target.clone(),
        source: std::io::Error::new(ErrorKind::InvalidInput, "target path has no file name"),
    })?;

    let parent = target.parent();
    if let Some(parent_dir) = parent {
        if !parent_dir.as_os_str().is_empty() {
            fs::create_dir_all(parent_dir).map_err(|source| SettingsEditError::Io {
                path: parent_dir.to_path_buf(),
                source,
            })?;
        }
    }

    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(".{}.{}.{seq}.tmp", file_name.to_string_lossy(), std::process::id());
    let tmp_path = match parent {
        Some(parent_dir) if !parent_dir.as_os_str().is_empty() => parent_dir.join(tmp_name),
        _ => PathBuf::from(tmp_name),
    };

    if let Err(source) = fs::write(&tmp_path, contents) {
        let _ = fs::remove_file(&tmp_path);
        return Err(SettingsEditError::Io { path: tmp_path, source });
    }

    if let Err(source) = fs::rename(&tmp_path, &target) {
        let _ = fs::remove_file(&tmp_path);
        return Err(SettingsEditError::Io { path: target, source });
    }

    Ok(target)
}

pub(super) fn parse_doc_v2(source: &str) -> Result<KdlDocument, SettingsEditError> {
    KdlDocument::parse_v2(source).map_err(|err| {
        let detail = err
            .diagnostics
            .first()
            .and_then(|d| d.message.clone().or_else(|| d.label.clone()))
            .unwrap_or_else(|| err.to_string());
        SettingsEditError::KdlParse(detail)
    })
}

pub(super) fn normalize_shell_key(name: &str) -> String {
    name.replace('-', "_")
}

pub(super) fn ensure_last_node_terminated(doc: &mut KdlDocument) {
    if doc.nodes().is_empty() {
        if let Some(fmt) = doc.format_mut() {
            if !fmt.leading.is_empty() && !fmt.leading.ends_with('\n') {
                fmt.leading.push('\n');
            }
        }
        return;
    }

    if let Some(last) = doc.nodes_mut().last_mut() {
        let has_children = last.children().is_some();
        match last.format_mut() {
            None => {
                last.set_format(KdlNodeFormat {
                    terminator: "\n".into(),
                    before_children: if has_children { " ".into() } else { String::new() },
                    ..Default::default()
                });
            }
            Some(fmt) => {
                if fmt.terminator.trim() != ";" && !fmt.terminator.ends_with('\n') {
                    fmt.terminator.push('\n');
                }
            }
        }
    }
}

fn new_line_node_indented(name: &str, indent: &str) -> KdlNode {
    let mut node = KdlNode::new(name);
    node.set_format(KdlNodeFormat {
        leading: indent.into(),
        terminator: "\n".into(),
        ..Default::default()
    });
    node
}

fn new_line_node(name: &str) -> KdlNode {
    new_line_node_indented(name, "")
}

pub(super) fn find_or_append_top_node<'a>(
    doc: &'a mut KdlDocument,
    name: &str,
    indent: &str,
) -> &'a mut KdlNode {
    let target_key = normalize_shell_key(name);
    if let Some(idx) = doc
        .nodes()
        .iter()
        .rposition(|n| normalize_shell_key(n.name().value()) == target_key)
    {
        return &mut doc.nodes_mut()[idx];
    }

    ensure_last_node_terminated(doc);
    let node =
        if indent.is_empty() { new_line_node(name) } else { new_line_node_indented(name, indent) };
    doc.nodes_mut().push(node);
    doc.nodes_mut().last_mut().expect("just pushed node")
}

pub(super) fn set_entry_value_preserving_format(entry: &mut KdlEntry, value: KdlValue) {
    *entry.value_mut() = value.clone();
    if let Some(fmt) = entry.format_mut() {
        fmt.value_repr = value.to_string();
    }
}

pub(super) fn upsert_property(node: &mut KdlNode, canonical_key: &str, value: KdlValue) {
    let target_key = normalize_shell_key(canonical_key);
    if let Some(entry) = node.entries_mut().iter_mut().rev().find(|e| {
        e.name()
            .is_some_and(|n| normalize_shell_key(n.value()) == target_key)
    }) {
        set_entry_value_preserving_format(entry, value);
    } else {
        node.entries_mut()
            .push(KdlEntry::new_prop(KdlIdentifier::from(canonical_key), value));
    }
}

pub(super) fn remove_property(node: &mut KdlNode, canonical_key: &str) {
    let target_key = normalize_shell_key(canonical_key);
    node.entries_mut().retain(|e| {
        !e.name()
            .is_some_and(|n| normalize_shell_key(n.value()) == target_key)
    });
}

fn new_block_node(name: &str, positional_arg: Option<&str>, indent: &str) -> KdlNode {
    let mut node = KdlNode::new(name);
    if let Some(arg) = positional_arg {
        node.entries_mut()
            .push(KdlEntry::new(KdlValue::String(arg.into())));
    }
    node.set_children(KdlDocument::new());
    node.set_format(KdlNodeFormat {
        leading: indent.into(),
        before_children: " ".into(),
        terminator: "\n".into(),
        ..Default::default()
    });
    node
}

fn ensure_node_children<'a>(node: &'a mut KdlNode) -> &'a mut KdlDocument {
    if node.children().is_none() {
        if let Some(fmt) = node.format_mut() {
            if fmt.before_children.is_empty() {
                fmt.before_children = " ".into();
            }
        }
    }
    node.ensure_children()
}

pub(super) fn ensure_block_node<'a>(doc: &'a mut KdlDocument, name: &str) -> &'a mut KdlDocument {
    if let Some(idx) = doc.nodes().iter().rposition(|n| n.name().value() == name) {
        return ensure_node_children(&mut doc.nodes_mut()[idx]);
    }

    ensure_last_node_terminated(doc);
    doc.nodes_mut().push(new_block_node(name, None, ""));
    let last = doc.nodes_mut().last_mut().expect("just pushed block node");
    ensure_node_children(last)
}

fn first_positional_string(node: &KdlNode) -> Option<&str> {
    node.entries()
        .iter()
        .find(|e| e.name().is_none())
        .and_then(|e| e.value().as_string())
}

pub(super) fn ensure_output_block<'a>(
    doc: &'a mut KdlDocument,
    connector: &str,
) -> &'a mut KdlDocument {
    if let Some(idx) = doc.nodes().iter().rposition(|n| {
        n.name().value() == "output" && first_positional_string(n) == Some(connector)
    }) {
        return ensure_node_children(&mut doc.nodes_mut()[idx]);
    }

    ensure_last_node_terminated(doc);
    doc.nodes_mut()
        .push(new_block_node("output", Some(connector), ""));
    let last = doc
        .nodes_mut()
        .last_mut()
        .expect("just pushed output block");
    ensure_node_children(last)
}

pub(super) fn ensure_nested_block<'a>(
    parent: &'a mut KdlDocument,
    name: &str,
    indent: &str,
) -> &'a mut KdlDocument {
    if let Some(idx) = parent
        .nodes()
        .iter()
        .rposition(|n| n.name().value() == name)
    {
        return ensure_node_children(&mut parent.nodes_mut()[idx]);
    }

    ensure_last_node_terminated(parent);
    parent.nodes_mut().push(new_block_node(name, None, indent));
    let last = parent
        .nodes_mut()
        .last_mut()
        .expect("just pushed nested block");
    ensure_node_children(last)
}

pub(super) fn upsert_child_scalar(
    block: &mut KdlDocument,
    key: &str,
    value: KdlValue,
    indent: &str,
) {
    if let Some(node) = block
        .nodes_mut()
        .iter_mut()
        .rev()
        .find(|n| n.name().value() == key)
    {
        if let Some(entry) = node.entries_mut().iter_mut().find(|e| e.name().is_none()) {
            set_entry_value_preserving_format(entry, value);
        } else {
            node.entries_mut().push(KdlEntry::new(value));
        }
        return;
    }

    ensure_last_node_terminated(block);
    let mut child = KdlNode::new(key);
    child.entries_mut().push(KdlEntry::new(value));
    child.set_format(KdlNodeFormat {
        leading: indent.into(),
        terminator: "\n".into(),
        ..Default::default()
    });
    block.nodes_mut().push(child);
}
