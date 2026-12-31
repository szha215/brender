use serde::Serialize;
use serde_json::Value;

use super::codec::{fs_bool, fs_int, fs_reference, fs_string};

pub const COLLECTION: &str = "records";

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StructuredQuery {
    pub from: Vec<CollectionSelector>,
    #[serde(rename = "where", skip_serializing_if = "Option::is_none")]
    pub filter: Option<QueryFilter>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub order_by: Vec<OrderSpec>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_at: Option<CursorSpec>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<i32>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CollectionSelector {
    pub collection_id: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum QueryFilter {
    FieldFilter(FieldFilterSpec),
    CompositeFilter(CompositeFilterSpec),
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CompositeFilterSpec {
    pub op: &'static str,
    pub filters: Vec<QueryFilter>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FieldFilterSpec {
    pub field: FieldReference,
    pub op: &'static str,
    pub value: Value,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FieldReference {
    pub field_path: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OrderSpec {
    pub field: FieldReference,
    pub direction: &'static str,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CursorSpec {
    pub values: Vec<Value>,
    pub before: bool,
}

#[must_use]
pub fn field_filter(field: &str, op: &'static str, value: Value) -> QueryFilter {
    QueryFilter::FieldFilter(FieldFilterSpec {
        field: FieldReference {
            field_path: field.to_owned(),
        },
        op,
        value,
    })
}

#[must_use]
pub fn and_filters(mut filters: Vec<QueryFilter>) -> Option<QueryFilter> {
    match filters.len() {
        0 => None,
        1 => filters.pop(),
        _ => Some(QueryFilter::CompositeFilter(CompositeFilterSpec {
            op: "AND",
            filters,
        })),
    }
}

#[must_use]
pub fn order_by(field: &str, direction: &'static str) -> OrderSpec {
    OrderSpec {
        field: FieldReference {
            field_path: field.to_owned(),
        },
        direction,
    }
}

#[must_use]
pub fn query_of_kind(kind: &str, project: Option<&str>, owner: Option<&str>) -> StructuredQuery {
    let mut filters = vec![field_filter("kind", "EQUAL", fs_string(kind))];
    if let Some(proj) = project {
        filters.push(field_filter("project", "EQUAL", fs_string(proj)));
    }
    if let Some(own) = owner {
        filters.push(field_filter("owner", "EQUAL", fs_string(own)));
    }
    base_query(and_filters(filters), Vec::new(), None, None)
}

#[must_use]
pub fn query_paged(
    kind: &str,
    project: Option<&str>,
    cursor: Option<(i64, &str)>,
    limit: usize,
) -> StructuredQuery {
    let mut filters = vec![field_filter("kind", "EQUAL", fs_string(kind))];
    if let Some(proj) = project {
        filters.push(field_filter("project", "EQUAL", fs_string(proj)));
    }
    paged_tail(filters, cursor, limit)
}

#[must_use]
pub fn query_paged_days(
    kind: &str,
    first_day: &str,
    last_day: &str,
    project: Option<&str>,
    cursor: Option<(i64, &str)>,
    limit: usize,
) -> StructuredQuery {
    let mut filters = vec![field_filter("kind", "EQUAL", fs_string(kind))];
    if let Some(proj) = project {
        filters.push(field_filter("project", "EQUAL", fs_string(proj)));
    }
    filters.push(field_filter(
        "day",
        "GREATER_THAN_OR_EQUAL",
        fs_string(first_day),
    ));
    filters.push(field_filter(
        "day",
        "LESS_THAN_OR_EQUAL",
        fs_string(last_day),
    ));
    paged_tail(filters, cursor, limit)
}

#[must_use]
pub fn query_commands(session_id: &str, after_sequence: i64, limit: usize) -> StructuredQuery {
    let filters = vec![
        field_filter("kind", "EQUAL", fs_string("Command")),
        field_filter("owner", "EQUAL", fs_string(session_id)),
        field_filter("position", "GREATER_THAN", fs_int(after_sequence)),
    ];
    let lim = i32::try_from(limit).unwrap_or(i32::MAX);
    base_query(
        and_filters(filters),
        vec![order_by("position", "ASCENDING")],
        None,
        Some(lim),
    )
}

#[must_use]
pub fn query_open_records() -> StructuredQuery {
    base_query(
        Some(field_filter("is_open", "EQUAL", fs_bool(true))),
        Vec::new(),
        None,
        None,
    )
}

#[must_use]
pub fn query_due_cleanups(due_us: i64, limit: usize) -> StructuredQuery {
    let lim = i32::try_from(limit).unwrap_or(i32::MAX);
    base_query(
        Some(field_filter("due", "LESS_THAN_OR_EQUAL", fs_int(due_us))),
        vec![order_by("due", "ASCENDING")],
        None,
        Some(lim),
    )
}

#[must_use]
pub fn query_bill_days(first_doc_name: &str, last_doc_name: &str) -> StructuredQuery {
    let filters = vec![
        field_filter(
            "__name__",
            "GREATER_THAN_OR_EQUAL",
            fs_reference(first_doc_name),
        ),
        field_filter(
            "__name__",
            "LESS_THAN_OR_EQUAL",
            fs_reference(last_doc_name),
        ),
    ];
    base_query(and_filters(filters), Vec::new(), None, None)
}

fn paged_tail(
    filters: Vec<QueryFilter>,
    cursor: Option<(i64, &str)>,
    limit: usize,
) -> StructuredQuery {
    let start_at = cursor.map(|(pos, key)| CursorSpec {
        values: vec![fs_int(pos), fs_string(key)],
        before: false,
    });
    let lim = i32::try_from(limit.saturating_add(1)).unwrap_or(i32::MAX);
    base_query(
        and_filters(filters),
        vec![
            order_by("position", "DESCENDING"),
            order_by("key", "DESCENDING"),
        ],
        start_at,
        Some(lim),
    )
}

fn base_query(
    filter: Option<QueryFilter>,
    order_by: Vec<OrderSpec>,
    start_at: Option<CursorSpec>,
    limit: Option<i32>,
) -> StructuredQuery {
    StructuredQuery {
        from: vec![CollectionSelector {
            collection_id: COLLECTION.to_owned(),
        }],
        filter,
        order_by,
        start_at,
        limit,
    }
}
