//! Shared list query parsing, search/filter predicates, and pagination headers.
//!
//! Every list endpoint accepts the same DataTable-style query surface:
//! `page`, `per_page` (clamped 1..=100), `show`, `q` (legacy alias `search`),
//! `sort` (alias `order_by`), `order` (`asc`/`desc`), and exact
//! `filter[field]` keys. Column allowlists stay in each module; this module
//! only parses the query and builds parameterised SeaORM predicates.

use std::collections::{BTreeMap, HashMap};

use axum::http::{header, HeaderMap, HeaderValue};
use sea_orm::sea_query::{Expr, Func, LikeExpr};
use sea_orm::{ColumnTrait, Condition, Order};

pub const DEFAULT_PAGE: u64 = 1;
pub const DEFAULT_PER_PAGE: u64 = 20;
pub const MAX_PER_PAGE: u64 = 100;

/// Parsed common list query. Values are normalised once so handlers never
/// divide/multiply unbounded `page`/`per_page` inputs directly.
#[derive(Debug, Clone)]
pub struct ListQuery {
    /// 1-based page, always >= 1.
    pub page: u64,
    /// Page size, always in 1..=100.
    pub per_page: u64,
    pub show: Option<String>,
    /// Search needle (`q`, falling back to legacy `search`).
    pub q: Option<String>,
    /// Requested sort key (`sort`, falling back to legacy `order_by`).
    pub sort: Option<String>,
    /// True when `order=desc` (case-insensitive); default ascending.
    pub desc: bool,
    /// Lower-cased `filter[field]` pairs (ignored when value is empty).
    pub filters: BTreeMap<String, String>,
}

impl ListQuery {
    pub fn from_params(params: &HashMap<String, String>) -> Self {
        Self::from_params_with_default_per_page(params, DEFAULT_PER_PAGE)
    }

    pub fn from_params_with_default_per_page(
        params: &HashMap<String, String>,
        default_per_page: u64,
    ) -> Self {
        let trimmed = |key: &str| -> Option<&str> {
            params.get(key).map(|s| s.trim()).filter(|s| !s.is_empty())
        };
        let page = trimmed("page")
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(DEFAULT_PAGE)
            .max(1);
        let per_page = trimmed("per_page")
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(default_per_page)
            .clamp(1, MAX_PER_PAGE);
        let show = trimmed("show").map(str::to_owned);
        let q = trimmed("q")
            .or_else(|| trimmed("search"))
            .map(str::to_owned);
        let sort = trimmed("sort")
            .or_else(|| trimmed("order_by"))
            .map(str::to_owned);
        let desc = trimmed("order")
            .map(|s| s.eq_ignore_ascii_case("desc"))
            .unwrap_or(false);
        let mut filters = BTreeMap::new();
        for (key, value) in params {
            let Some(rest) = key.strip_prefix("filter[") else {
                continue;
            };
            let Some(field) = rest.strip_suffix(']') else {
                continue;
            };
            let field = field.trim().to_ascii_lowercase();
            let value = value.trim();
            if !field.is_empty() && !value.is_empty() {
                filters.insert(field, value.to_owned());
            }
        }
        Self {
            page,
            per_page,
            show,
            q,
            sort,
            desc,
            filters,
        }
    }

    /// SeaORM order direction for this query.
    pub fn order(&self) -> Order {
        if self.desc {
            Order::Desc
        } else {
            Order::Asc
        }
    }

    /// Look up a lower-cased `filter[field]` value.
    pub fn filter(&self, field: &str) -> Option<&str> {
        self.filters
            .get(&field.to_ascii_lowercase())
            .map(String::as_str)
    }

    /// `show=all` + `<resource>_all` permission check (tenant scoping parity).
    pub fn wants_all(&self, claims: &pbx_core::auth::Claims, all_perm: &str) -> bool {
        crate::tenant::wants_all(claims, self.show.as_deref(), all_perm)
    }

    /// Page index safe to hand to SeaORM's paginator. Out-of-range pages
    /// (including `u64::MAX`) return `None` so `page_size * page` can never
    /// overflow in debug builds.
    pub fn page_index(&self, total: u64) -> Option<u64> {
        safe_page_index(self.page, self.per_page, total)
    }
}

/// Safe 0-based page index for SeaORM's `Paginator::fetch_page`.
#[must_use]
pub fn safe_page_index(page: u64, per_page: u64, total: u64) -> Option<u64> {
    let per_page = per_page.clamp(1, MAX_PER_PAGE);
    let page = page.max(1);
    let pages = total.div_ceil(per_page);
    let index = page - 1;
    if index >= pages {
        None
    } else {
        Some(index)
    }
}

/// Escape LIKE metacharacters so user input is matched literally.
#[must_use]
pub fn escape_like(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '%' => out.push_str("\\%"),
            '_' => out.push_str("\\_"),
            _ => out.push(ch),
        }
    }
    out
}

/// Case-insensitive (via `LOWER`) parameterised contains expression.
/// Uses SeaORM/sea-query expressions only — no raw SQL.
#[must_use]
pub fn ci_contains<C>(column: C, needle: &str) -> Expr
where
    C: ColumnTrait,
{
    let pattern = format!("%{}%", escape_like(&needle.to_lowercase()));
    let lowered = Func::lower(Expr::col(column.as_column_ref()));
    sea_orm::sea_query::ExprTrait::like(lowered, LikeExpr::new(pattern).escape('\\'))
}

/// Case-insensitive equality expression (used by `filter[field]`).
#[must_use]
pub fn ci_equals<C>(column: C, value: &str) -> Expr
where
    C: ColumnTrait,
{
    let lowered = Func::lower(Expr::col(column.as_column_ref()));
    sea_orm::sea_query::ExprTrait::eq(lowered, value.to_lowercase())
}

/// OR of case-insensitive contains over an allowlisted column set.
#[must_use]
pub fn search_condition<C>(columns: &[C], needle: &str) -> Condition
where
    C: ColumnTrait + Copy,
{
    let mut condition = Condition::any();
    for column in columns {
        condition = condition.add(ci_contains(*column, needle));
    }
    condition
}

/// Parse common boolean filter spellings.
#[must_use]
pub fn parse_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Parse raw query `page`/`per_page` with the shared defaults/clamps.
#[must_use]
pub fn parse_page_per_page(raw_query: &str) -> (u64, u64) {
    let mut page = DEFAULT_PAGE;
    let mut per_page = DEFAULT_PER_PAGE;
    for pair in raw_query.split('&') {
        let Some((key, value)) = pair.split_once('=') else {
            continue;
        };
        match key {
            "page" => {
                page = value.parse::<u64>().unwrap_or(DEFAULT_PAGE).max(1);
            }
            "per_page" => {
                per_page = value
                    .parse::<u64>()
                    .unwrap_or(DEFAULT_PER_PAGE)
                    .clamp(1, MAX_PER_PAGE);
            }
            _ => {}
        }
    }
    (page, per_page)
}

/// Build the `Link: rel="next"` value while preserving the original query
/// string (`q`, `filter[...]`, `sort`, `order`, `show`, ...). `page` and
/// `per_page` are replaced with the normalised next-page values.
#[must_use]
pub fn pagination_link(
    base: &str,
    raw_query: Option<&str>,
    next_page: u64,
    per_page: u64,
) -> String {
    let mut kept: Vec<String> = Vec::new();
    if let Some(query) = raw_query {
        for segment in query.split('&') {
            if segment.is_empty() {
                continue;
            }
            let key = segment.split('=').next().unwrap_or("");
            if key == "page" || key == "per_page" {
                continue;
            }
            kept.push(segment.to_owned());
        }
    }
    kept.push(format!("page={next_page}"));
    kept.push(format!("per_page={per_page}"));
    let sep = if base.contains('?') { '&' } else { '?' };
    format!("<{base}{sep}{}>; rel=\"next\"", kept.join("&"))
}

/// Pagination headers with a `Link` that preserves the request's filters/q.
#[must_use]
pub fn paged_headers_with_query(
    base: &str,
    raw_query: Option<&str>,
    page: u64,
    per_page: u64,
    total: u64,
) -> HeaderMap {
    let mut headers = HeaderMap::new();
    if let Ok(total_value) = HeaderValue::from_str(&total.to_string()) {
        headers.insert("x-total-count", total_value);
    }
    let page = page.max(1);
    let per_page = per_page.clamp(1, MAX_PER_PAGE);
    if page.saturating_mul(per_page) < total {
        let next = page.saturating_add(1);
        let link = pagination_link(base, raw_query, next, per_page);
        if let Ok(value) = HeaderValue::from_str(&link) {
            headers.insert(header::LINK, value);
        }
    }
    headers.insert(
        "access-control-expose-headers",
        HeaderValue::from_static("X-Total-Count, Link"),
    );
    headers
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn parses_aliases_and_clamps() {
        let q = ListQuery::from_params(&params(&[
            ("page", "0"),
            ("per_page", "500"),
            ("search", "  Alice "),
            ("order_by", "username"),
            ("order", "DESC"),
            ("show", "all"),
            ("filter[enabled]", " true "),
            ("q", ""),
        ]));
        assert_eq!(q.page, 1);
        assert_eq!(q.per_page, 100);
        assert_eq!(q.q.as_deref(), Some("Alice"));
        assert_eq!(q.sort.as_deref(), Some("username"));
        assert!(q.desc);
        assert_eq!(q.show.as_deref(), Some("all"));
        assert_eq!(q.filter("ENABLED"), Some("true"));
    }

    #[test]
    fn safe_page_index_handles_u64_max() {
        assert_eq!(safe_page_index(1, 20, 45), Some(0));
        assert_eq!(safe_page_index(3, 20, 45), Some(2));
        assert_eq!(safe_page_index(4, 20, 45), None);
        assert_eq!(safe_page_index(u64::MAX, 100, 45), None);
    }

    #[test]
    fn link_preserves_query_and_overflow_headers() {
        let headers = paged_headers_with_query(
            "/api/v1/users",
            Some("page=1&per_page=1&q=alice&filter%5Benabled%5D=true&sort=username"),
            1,
            1,
            3,
        );
        let link = headers
            .get(header::LINK)
            .and_then(|v| v.to_str().ok())
            .expect("link");
        assert!(link.contains("q=alice"), "{link}");
        assert!(link.contains("filter%5Benabled%5D=true"), "{link}");
        assert!(link.contains("sort=username"), "{link}");
        assert!(
            link.contains("?page=2&") || link.contains("&page=2&"),
            "{link}"
        );
        assert!(
            !link.contains("?page=1&") && !link.contains("&page=1&"),
            "{link}"
        );
        // Huge page must not overflow debug arithmetic or emit a bogus next link.
        let huge = paged_headers_with_query("/api/v1/users", None, u64::MAX, 100, u64::MAX);
        assert!(huge.get(header::LINK).is_none());
        let expected = u64::MAX.to_string();
        assert_eq!(
            huge.get("x-total-count").and_then(|v| v.to_str().ok()),
            Some(expected.as_str())
        );
    }

    #[test]
    fn escapes_like_metacharacters() {
        assert_eq!(escape_like("50%_off\\"), "50\\%\\_off\\\\");
    }
}
