//! Public Responses parts may finish independently of whole messages. Reconcile
//! every declared coordinate without inventing positions for compatibility deltas.
use std::collections::BTreeMap;

use serde_json::Value;

use super::{public_part, reconcile};
use crate::client::{
    FinalizedResponsePart as Part, FinalizedResponsePartKind as Kind, FinalizedResponseParts,
};

fn check_slot(item: &Value, index: usize, evidence: &Part, compare_text: bool) -> Result<(), ()> {
    if item["role"] != "assistant"
        || item["id"]
            .as_str()
            .zip(evidence.item_id.as_deref())
            .is_some_and(|(a, b)| a != b)
    {
        return Err(());
    }
    let (kind, text) = if let Some(text) = item["content"].as_str() {
        if index != 0 {
            return Err(());
        }
        (Kind::OutputText, text)
    } else {
        let part = item["content"]
            .as_array()
            .and_then(|parts| parts.get(index))
            .ok_or(())?;
        let kind = match part["type"].as_str() {
            Some("output_text") => Kind::OutputText,
            Some("refusal") => Kind::Refusal,
            _ => return Err(()),
        };
        (kind, public_part(part).ok_or(())?)
    };
    (kind == evidence.kind && (!compare_text || text == evidence.text))
        .then_some(())
        .ok_or(())
}

type Positions = BTreeMap<(usize, usize), Part>;

/// A part-only public projection must have a defined order within each output.
/// Non-message items can occupy other output indices, so those need not be dense.
fn concat(parts: &Positions) -> Result<String, ()> {
    let mut prior = None;
    let mut out = String::new();
    for (&(output, content), part) in parts {
        if content
            != prior
                .filter(|&(i, _)| i == output)
                .map_or(0, |(_, n)| n + 1)
        {
            return Err(());
        }
        prior = Some((output, content));
        out.push_str(&part.text);
    }
    Ok(out)
}

/// Compare all present representations. A known position in a non-message
/// is a contradiction, not a source of text. Never recover an action here.
pub(in crate::session::stream_rules) fn reconcile_terminal(
    done: &BTreeMap<usize, Value>,
    envelope: Option<&Value>,
    streamed: &str,
    text_only: bool,
    evidence: &FinalizedResponseParts,
) -> Result<Option<String>, ()> {
    if evidence.invalid {
        return Err(());
    }
    if !evidence.unindexed_deltas && !evidence.deltas.is_empty() {
        // A provider may interleave distinct content slots. Do not accept
        // "ba" on screen when reassembling their declared order says "ab".
        let remaining = evidence.deltas.values().try_fold(streamed, |rest, part| {
            rest.strip_prefix(&part.text).ok_or(())
        })?;
        if !remaining.is_empty() {
            return Err(());
        }
    }
    let fallback = reconcile(evidence.tool_scope(), done, envelope, streamed, text_only)?;
    let final_items = envelope.and_then(Value::as_array);
    let has_raw_public = done
        .values()
        .chain(final_items.into_iter().flatten())
        .any(|i| i["role"] == "assistant");
    let check = |output: usize, content, part: &Part, full| -> Result<bool, ()> {
        let mut covered = false;
        for item in [done.get(&output), final_items.and_then(|v| v.get(output))]
            .into_iter()
            .flatten()
        {
            check_slot(item, content, part, full)?;
            covered = true;
        }
        Ok(covered)
    };
    for (&(output, content), delta) in &evidence.deltas {
        if !check(output, content, delta, true)? && has_raw_public {
            return Err(());
        }
    }
    let mut unaccounted = false;
    for (&(output, content), part) in &evidence.parts {
        let covered = check(output, content, part, true)?;
        if has_raw_public && !covered {
            // Returning only the raw projection would drop this part.
            return Err(());
        }
        let streamed_part = evidence.deltas.get(&(output, content));
        if streamed_part.is_some_and(|d| d.kind != part.kind || d.text != part.text) {
            return Err(());
        }
        if !streamed.is_empty() && !streamed_part.is_some_and(|d| d.text == part.text) {
            if !evidence.unindexed_deltas {
                return Err(());
            }
            if !part.text.is_empty() && evidence.unindexed_kind != Some(part.kind) {
                return Err(());
            }
            unaccounted = true;
        }
    }
    if !streamed.is_empty() {
        // Deltas without coordinates can compare only as a complete ordered
        // projection, never by finding a coincidentally equal substring.
        if unaccounted && concat(&evidence.parts)? != streamed {
            return Err(());
        }
        return Ok(None);
    }
    if has_raw_public || evidence.parts.is_empty() {
        return Ok(fallback);
    }
    let public = concat(&evidence.parts)?;
    Ok((!public.is_empty()).then_some(public))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn part(kind: Kind, text: &str) -> Part {
        Part {
            kind,
            text: text.to_owned(),
            item_id: Some("msg".into()),
        }
    }

    #[test]
    fn dedicated_part_receipts_settle_once_in_output_order_never_import_an_action() {
        let mut e = FinalizedResponseParts::default();
        e.parts.insert((1, 1), part(Kind::Refusal, "🐟"));
        e.parts.insert((1, 0), part(Kind::OutputText, "例"));
        let raw = BTreeMap::from([(0, json!({"type":"reasoning", "summary":[]}))]);
        assert_eq!(
            reconcile_terminal(&raw, None, "", false, &e),
            Ok(Some("例🐟".into()))
        );
        let frame = json!([{"type":"reasoning"}, {"type":"message","role":"assistant", "id":"msg","content":[{"type":"output_text","text":"例"},{"type":"refusal","refusal":"🐟"}]}]);
        assert_eq!(
            reconcile_terminal(&raw, Some(&frame), "", true, &e),
            Ok(Some("例🐟".into()))
        );
        for (ptr, bad) in [
            ("/1/id", json!("other")),
            ("/1/role", json!("user")),
            ("/1/content/1", json!({"type":"output_text","text":"🐟"})),
            ("/1/content/0/text", json!("other")),
        ] {
            let mut conflict = frame.clone();
            *conflict.pointer_mut(ptr).unwrap() = bad;
            assert!(reconcile_terminal(&raw, Some(&conflict), "", false, &e).is_err());
        }
        e.parts.remove(&(1, 0));
        assert!(reconcile_terminal(&raw, None, "", false, &e).is_err());
    }

    #[test]
    fn an_unindexed_chunk_cannot_erase_a_known_slot_or_index_mismatch() {
        let mut e = FinalizedResponseParts::default();
        e.unindexed_deltas = true;
        e.unindexed_kind = Some(Kind::OutputText);
        e.deltas.insert((0, 0), part(Kind::OutputText, "a"));
        let message = |first, second| {
            json!([{"id":"msg", "type":"message","role":"assistant","content":[
            {"type":"output_text","text":first},{"type":"output_text","text":second}]}])
        };
        assert_eq!(
            reconcile_terminal(&BTreeMap::new(), Some(&message("a", "b")), "ab", false, &e),
            Ok(None)
        );
        assert!(
            reconcile_terminal(&BTreeMap::new(), Some(&message("ab", "")), "ab", false, &e)
                .is_err()
        );
        let d = e.deltas.remove(&(0, 0)).unwrap();
        e.deltas.insert((2, 0), d);
        assert!(
            reconcile_terminal(&BTreeMap::new(), Some(&message("a", "b")), "ab", false, &e)
                .is_err()
        );
    }

    #[test]
    fn indexed_delta_order_and_finalized_part_order_cannot_disagree() {
        let mut e = FinalizedResponseParts::default();
        e.deltas.insert((0, 0), part(Kind::OutputText, "one"));
        e.deltas.insert((0, 1), part(Kind::OutputText, "two"));
        assert_eq!(
            reconcile_terminal(&BTreeMap::new(), None, "onetwo", true, &e),
            Ok(None)
        );
        assert!(reconcile_terminal(&BTreeMap::new(), None, "twoone", true, &e).is_err());
    }

    #[test]
    fn unindexed_deltas_may_agree_with_complete_parts_not_mismatched_fragments_or_kinds() {
        let empty = BTreeMap::new();
        let mut e = FinalizedResponseParts::default();
        e.unindexed_deltas = true;
        e.unindexed_kind = Some(Kind::OutputText);
        e.parts.insert((0, 0), part(Kind::OutputText, "甲"));
        e.parts.insert((0, 1), part(Kind::OutputText, "乙"));
        assert_eq!(reconcile_terminal(&empty, None, "甲乙", true, &e), Ok(None));
        assert!(reconcile_terminal(&empty, None, "甲乙丙", true, &e).is_err());
        e.parts.get_mut(&(0, 1)).unwrap().kind = Kind::Refusal;
        assert!(reconcile_terminal(&empty, None, "甲乙", true, &e).is_err());
    }
}
