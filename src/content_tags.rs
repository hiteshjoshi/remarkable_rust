//! Tolerant extraction of native document and page tags from `.content`.
//!
//! Firmware adds unrelated fields to this blob over time, so tag extraction
//! intentionally reads only the small shape it owns and treats malformed or
//! missing data as empty.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct PageTag {
    pub page_uuid: String,
    /// 1-based display position among pages whose numeric `deleted.value` is
    /// absent or zero, in tablet display order. Only values >= 1 are deleted.
    /// This is the `page_no` a caller passes to `fetch_page_chunks`. PDF slot
    /// mapping can differ because inserted pages and missing `.rm` blobs are
    /// represented separately.
    pub page_no: u32,
    pub tag: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct ContentTags {
    pub doc_tags: Vec<String>,
    pub page_tags: Vec<PageTag>,
}

pub fn parse_content_tags(bytes: &[u8]) -> ContentTags {
    let Ok(root) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return ContentTags::default();
    };
    let Some(object) = root.as_object() else {
        return ContentTags::default();
    };

    let mut page_order = HashMap::new();
    if let Some(pages) = object
        .get("cPages")
        .and_then(serde_json::Value::as_object)
        .and_then(|c_pages| c_pages.get("pages"))
        .and_then(serde_json::Value::as_array)
    {
        for page in pages {
            if page
                .pointer("/deleted/value")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                >= 1
            {
                continue;
            }
            let Some(page) = page.as_object() else {
                continue;
            };
            let Some(page_uuid) = page.get("id").and_then(serde_json::Value::as_str) else {
                continue;
            };
            if page_order.contains_key(page_uuid) {
                continue;
            }
            let page_no = u32::try_from(page_order.len().saturating_add(1)).unwrap_or(u32::MAX);
            page_order.insert(page_uuid, page_no);
        }
    } else if let Some(pages) = object.get("pages").and_then(serde_json::Value::as_array) {
        for page_uuid in pages.iter().filter_map(serde_json::Value::as_str) {
            if page_order.contains_key(page_uuid) {
                continue;
            }
            let page_no = u32::try_from(page_order.len().saturating_add(1)).unwrap_or(u32::MAX);
            page_order.insert(page_uuid, page_no);
        }
    }

    let mut doc_tags = Vec::new();
    let mut seen_doc_tags = HashSet::new();
    if let Some(tags) = object.get("tags").and_then(serde_json::Value::as_array) {
        for name in tags.iter().filter_map(|tag| {
            tag.as_object()
                .and_then(|tag| tag.get("name"))
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
        }) {
            if seen_doc_tags.insert(name) {
                doc_tags.push(name.to_owned());
            }
        }
    }

    let mut page_tags = Vec::new();
    let mut seen_page_tags = HashSet::new();
    if let Some(tags) = object.get("pageTags").and_then(serde_json::Value::as_array) {
        for tag in tags {
            let Some(tag) = tag.as_object() else {
                continue;
            };
            let Some(name) = tag
                .get("name")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
            else {
                continue;
            };
            let Some(page_uuid) = tag.get("pageId").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let Some(page_no) = page_order.get(page_uuid).copied() else {
                continue;
            };
            if seen_page_tags.insert((page_uuid, name)) {
                page_tags.push(PageTag {
                    page_uuid: page_uuid.to_owned(),
                    page_no,
                    tag: name.to_owned(),
                });
            }
        }
    }
    page_tags.sort_by(|left, right| {
        left.page_no
            .cmp(&right.page_no)
            .then_with(|| left.tag.cmp(&right.tag))
    });

    ContentTags {
        doc_tags,
        page_tags,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_v2_cpages_with_doc_and_page_tags() {
        let parsed = parse_content_tags(
            br#"{"cPages":{"pages":[{"id":"p1"},{"id":"p2"},{"id":"p3"}]},"tags":[{"name":"a"},{"name":"b"}],"pageTags":[{"name":"x","pageId":"p1"},{"name":"y","pageId":"p3"}]}"#,
        );
        assert_eq!(parsed.doc_tags, ["a", "b"]);
        assert_eq!(
            parsed.page_tags,
            [
                PageTag {
                    page_uuid: "p1".into(),
                    page_no: 1,
                    tag: "x".into()
                },
                PageTag {
                    page_uuid: "p3".into(),
                    page_no: 3,
                    tag: "y".into()
                },
            ]
        );
    }

    #[test]
    fn deleted_cpages_entry_shifts_page_no_and_drops_its_tags() {
        let parsed = parse_content_tags(
            br#"{"cPages":{"pages":[{"id":"p1"},{"id":"p2","deleted":{"value":1}},{"id":"p3"}]},"pageTags":[{"name":"x","pageId":"p2"},{"name":"y","pageId":"p3"}]}"#,
        );
        assert_eq!(
            parsed.page_tags,
            [PageTag {
                page_uuid: "p3".into(),
                page_no: 2,
                tag: "y".into()
            }]
        );
    }

    #[test]
    fn zero_deleted_value_is_counted_as_a_live_page() {
        let parsed = parse_content_tags(
            br#"{"cPages":{"pages":[{"id":"p1"},{"id":"p2","deleted":{"value":0}},{"id":"p3"}]},"pageTags":[{"name":"x","pageId":"p2"},{"name":"y","pageId":"p3"}]}"#,
        );
        assert_eq!(
            parsed.page_tags,
            [
                PageTag {
                    page_uuid: "p2".into(),
                    page_no: 2,
                    tag: "x".into()
                },
                PageTag {
                    page_uuid: "p3".into(),
                    page_no: 3,
                    tag: "y".into()
                },
            ]
        );
    }

    #[test]
    fn non_numeric_deleted_is_not_a_tombstone() {
        let parsed = parse_content_tags(
            br#"{"cPages":{"pages":[{"id":"p1"},{"id":"p2","deleted":true},{"id":"p3"}]},"pageTags":[{"name":"x","pageId":"p2"},{"name":"y","pageId":"p3"}]}"#,
        );
        assert_eq!(
            parsed.page_tags,
            [
                PageTag {
                    page_uuid: "p2".into(),
                    page_no: 2,
                    tag: "x".into()
                },
                PageTag {
                    page_uuid: "p3".into(),
                    page_no: 3,
                    tag: "y".into()
                },
            ]
        );
    }

    #[test]
    fn parses_legacy_pages_array() {
        let parsed =
            parse_content_tags(br#"{"pages":["a","b"],"pageTags":[{"name":"t","pageId":"b"}]}"#);
        assert_eq!(
            parsed.page_tags,
            [PageTag {
                page_uuid: "b".into(),
                page_no: 2,
                tag: "t".into()
            }]
        );
    }

    #[test]
    fn empty_and_missing_tags_are_empty() {
        assert_eq!(parse_content_tags(br#"{}"#), ContentTags::default());
        assert_eq!(
            parse_content_tags(br#"{"tags":[],"pageTags":[]}"#),
            ContentTags::default()
        );
    }

    #[test]
    fn malformed_input_is_empty() {
        assert_eq!(parse_content_tags(b"not json"), ContentTags::default());
        assert_eq!(parse_content_tags(b"[]"), ContentTags::default());
        assert_eq!(
            parse_content_tags(br#"{"tags":5,"pageTags":"x"}"#),
            ContentTags::default()
        );
    }

    #[test]
    fn malformed_page_tag_entries_are_skipped() {
        let parsed = parse_content_tags(
            br#"{"pages":["a"],"pageTags":["bad",{"name":"missing"},{"name":"unknown","pageId":"z"},{"name":" ","pageId":"a"},{"name":"valid","pageId":"a"}]}"#,
        );
        assert_eq!(
            parsed.page_tags,
            [PageTag {
                page_uuid: "a".into(),
                page_no: 1,
                tag: "valid".into()
            }]
        );
    }

    #[test]
    fn trims_and_dedups() {
        let parsed = parse_content_tags(
            br#"{"pages":["a"],"tags":[{"name":" todo "},{"name":"todo"},{"name":""}],"pageTags":[{"name":" x ","pageId":"a"},{"name":"x","pageId":"a"}]}"#,
        );
        assert_eq!(parsed.doc_tags, ["todo"]);
        assert_eq!(
            parsed.page_tags,
            [PageTag {
                page_uuid: "a".into(),
                page_no: 1,
                tag: "x".into()
            }]
        );
    }

    #[test]
    fn real_firmware_shape() {
        let parsed = parse_content_tags(
            br#"{
                "fileType":"notebook","formatVersion":2,
                "cPages":{"lastOpened":{"timestamp":"1:2","value":"p2"},"original":{"timestamp":"0:0","value":-1},"pages":[
                    {"id":"p1","idx":{"timestamp":"1:1","value":"ba"},"template":{"timestamp":"1:1","value":"Blank"}},
                    {"id":"old","deleted":{"value":1},"idx":{"timestamp":"1:2","value":"bb"}},
                    {"id":"p2","idx":{"timestamp":"1:3","value":"bc"},"template":{"timestamp":"1:3","value":"Lines"}}
                ]},
                "tags":[{"name":"project","timestamp":1700000000000}],
                "pageTags":[{"name":"important","pageId":"p2","timestamp":1700000000001}]
            }"#,
        );
        assert_eq!(parsed.doc_tags, ["project"]);
        assert_eq!(
            parsed.page_tags,
            [PageTag {
                page_uuid: "p2".into(),
                page_no: 2,
                tag: "important".into()
            }]
        );
    }
}
