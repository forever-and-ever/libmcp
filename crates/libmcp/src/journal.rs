//! Bounded, replay-safe session transitions. A selection has one active scope
//! shared by all slots, but each slot retains its own private configuration.

mod compaction;

use self::compaction::{Change, Refusal};
use crate::{FramedMessage, RpcEnvelopeKind, parse_tool_call_meta};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io;

const MAX_ENTRIES: usize = 32;
const MAX_BYTES: usize = 1024 * 1024;

/// The immediate parent understands private selection receipts. Ordinary
/// standalone servers must not require this variable.
pub const SELECTION_ENV: &str = "LIBMCP_SELECTION_RECEIPTS";

/// Reserved tool-result metadata, consumed before forwarding a public response.
pub const SELECTION_META: &str = "io.libmcp/selection";

/// A successful selector's resolved identity, not a copy of the request.
/// The declared journal key names the canonical slot argument. The scope
/// argument is common to every retained slot of this tool. Never put
/// credentials, command lines or environment values in this receipt.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Selection {
    /// Canonical slot, even if the caller used an alias.
    pub slot: String,
    /// Canonical name of the shared argument.
    pub field: String,
    /// Fully resolved scope, independent of earlier calls.
    pub scope: String,
    /// Alternate spellings of the slot and scope arguments to discard.
    #[serde(default)]
    pub aliases: Vec<String>,
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

impl Selection {
    /// Whether the immediate parent requested selection receipts on its private pipe.
    pub fn requested() -> bool {
        std::env::var_os(SELECTION_ENV).as_deref() == Some(std::ffi::OsStr::new("1"))
    }

    fn validate<'k>(&self, key: &'k str) -> io::Result<&'k str> {
        let field = key
            .strip_prefix("/params/arguments/")
            .filter(|name| !name.is_empty() && !name.contains(['/', '~']))
            .ok_or_else(|| invalid("selection requires a top-level journal key"))?;
        if self.slot.is_empty()
            || self.scope.is_empty()
            || self.field.is_empty()
            || field == self.field
            || self
                .aliases
                .iter()
                .any(|alias| alias == field || alias == &self.field)
        {
            return Err(invalid("invalid selection receipt"));
        }
        Ok(field)
    }

    fn rebase(&self, request: &FramedMessage, slot: Option<&str>) -> io::Result<FramedMessage> {
        let mut value = request.value().clone();
        let arguments = value
            .pointer_mut("/params/arguments")
            .and_then(Value::as_object_mut)
            .ok_or_else(|| invalid("selection omitted arguments"))?;
        if let Some(name) = slot {
            for alias in &self.aliases {
                arguments.remove(alias);
            }
            arguments.insert(name.to_owned(), Value::String(self.slot.clone()));
        }
        arguments.insert(self.field.clone(), Value::String(self.scope.clone()));
        FramedMessage::parse(serde_json::to_vec(&value)?)
            .map_err(|_| invalid("invalid normalized request"))
    }
}

fn receipt(response: &FramedMessage) -> Option<&Value> {
    response
        .value()
        .pointer("/result/_meta")?
        .get(SELECTION_META)
}

/// Remove private receipt metadata while retaining all ordinary response fields.
/// Returns no replacement when the original bytes can be forwarded directly.
pub fn public_payload(response: &FramedMessage) -> io::Result<Option<Vec<u8>>> {
    if receipt(response).is_none() {
        return Ok(None);
    }
    let mut value = response.value().clone();
    if let Some(result) = value.get_mut("result").and_then(Value::as_object_mut)
        && let Some(meta) = result.get_mut("_meta").and_then(Value::as_object_mut)
    {
        meta.remove(SELECTION_META);
        if meta.is_empty() {
            result.remove("_meta");
        }
    }
    Ok(Some(serde_json::to_vec(&value)?))
}

fn slot<'a>(frame: &'a FramedMessage, key: &str) -> io::Result<Option<&'a Value>> {
    if !key.starts_with('/') {
        return Ok(None);
    }
    frame
        .value()
        .pointer(key)
        .filter(|v| v.is_string() || v.is_number() || v.is_boolean())
        .map(Some)
        .ok_or_else(|| invalid("session journal key must point to a scalar"))
}

/// An RPC error and an MCP tool error both forbid admitting the transition.
pub fn successful(response: &FramedMessage) -> bool {
    matches!(
        response.classify(),
        RpcEnvelopeKind::Response {
            has_error: false,
            ..
        }
    ) && matches!(
        response.value().pointer("/result/isError"),
        None | Some(Value::Bool(false))
    )
}

/// Record a successful journaled call. The journal remains a sequence of
/// ordinary requests, readable even by a predecessor without receipt support.
/// The selected slot moves to the end; no other tool is rebased or reordered.
/// Failure leaves the original journal intact.
pub fn record(
    entries: &mut Vec<FramedMessage>,
    key: &str,
    request: &FramedMessage,
    response: &FramedMessage,
) -> io::Result<()> {
    record_guarded(entries, key, request, response, |_, _| true)
}

/// A keyed tool may rebase session arguments only if it preserves the
/// durable operation key of *each* transformed call of that tool.
pub(crate) fn record_guarded(
    entries: &mut Vec<FramedMessage>,
    key: &str,
    request: &FramedMessage,
    response: &FramedMessage,
    preserves: impl Fn(&Value, &Value) -> bool,
) -> io::Result<()> {
    if !successful(response) {
        return Err(invalid("cannot journal a failed transition"));
    }
    let RpcEnvelopeKind::Request { method, .. } = request.classify() else {
        return Err(invalid("cannot journal a non-request"));
    };
    let tool = parse_tool_call_meta(request, &method)
        .ok_or_else(|| invalid("journal entry is not a tool call"))?
        .tool_name;
    let selection = receipt(response)
        .map(|raw| serde_json::from_value::<Selection>(raw.clone()))
        .transpose()
        .map_err(|_| invalid("malformed selection receipt"))?;
    let current = if let Some(selection) = &selection {
        selection.rebase(request, Some(selection.validate(key)?))?
    } else {
        request.clone()
    };
    if !preserves(request.value(), current.value()) {
        return Err(invalid("session call lacks stable replay authority"));
    }
    let selected = slot(&current, key)?.cloned();
    let size = current.payload().len();
    compaction::admit(entries, current, size, MAX_BYTES, MAX_ENTRIES, |entry| {
        let same_tool = entry
            .value()
            .pointer("/params/name")
            .and_then(Value::as_str)
            == Some(tool.as_str());
        if same_tool && slot(entry, key)? == selected.as_ref() {
            return Ok(Change::Retire);
        }
        if same_tool
            && let Some(selection) = &selection
            && entry
                .value()
                .pointer("/params/arguments")
                .and_then(|args| args.get(&selection.field))
                .and_then(Value::as_str)
                != Some(&selection.scope)
        {
            let rebased = selection.rebase(entry, None)?;
            if !preserves(entry.value(), rebased.value()) {
                return Err(invalid("session rebase changed a durable key"));
            }
            let size = rebased.payload().len();
            return Ok(Change::Rebase(rebased, size));
        }
        Ok(Change::Keep(entry.payload().len()))
    })
    .map_err(|reason| match reason {
        Refusal::Invalid(error) => error,
        Refusal::Duplicate => invalid("session journal contains duplicate slots"),
        Refusal::Full => invalid("session journal capacity exhausted"),
    })
}
