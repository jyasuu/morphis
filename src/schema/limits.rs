//! Query depth limiting that exempts introspection.
//!
//! async-graphql's built-in `limit_depth` counts introspection too, and the
//! standard introspection query (used by the admin UI and the MCP
//! `graphql_schema` tool) nests deeper than any sensible limit for data
//! queries. Depth is the main guard against response-size blowups through
//! relation cycles (`has_many` -> `belongs_to` -> `has_many` ...), so rather
//! than loosening it to let introspection through, we enforce it ourselves and
//! skip the `__schema` / `__type` roots.
//!
//! Depth counts nested fields: a root field is 1, so `{ materialsList { name } }`
//! has depth 2.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::config::{Config, RelationType};

use async_graphql::extensions::{Extension, ExtensionContext, ExtensionFactory, NextParseQuery};
use async_graphql::parser::types::{
    DocumentOperations, ExecutableDocument, FragmentDefinition, Selection, SelectionSet,
};
use async_graphql::{Name, Positioned, ServerError, ServerResult, Variables};

/// Rejects operations nested deeper than `max_depth` (introspection exempt).
pub(crate) struct DepthLimit {
    max_depth: usize,
}

impl DepthLimit {
    pub(crate) fn new(max_depth: usize) -> Self {
        Self { max_depth }
    }
}

impl ExtensionFactory for DepthLimit {
    fn create(&self) -> Arc<dyn Extension> {
        Arc::new(DepthLimitExtension {
            max_depth: self.max_depth,
        })
    }
}

struct DepthLimitExtension {
    max_depth: usize,
}

#[async_graphql::async_trait::async_trait]
impl Extension for DepthLimitExtension {
    async fn parse_query(
        &self,
        ctx: &ExtensionContext<'_>,
        query: &str,
        variables: &Variables,
        next: NextParseQuery<'_>,
    ) -> ServerResult<ExecutableDocument> {
        let doc = next.run(ctx, query, variables).await?;
        let depth = max_depth(&doc);
        if depth > self.max_depth {
            return Err(ServerError::new(
                format!(
                    "Query is nested too deep ({depth} levels, maximum is {})",
                    self.max_depth
                ),
                None,
            ));
        }
        Ok(doc)
    }
}

/// Depth-limit violation message for a raw query, if any. Checked before
/// the cost ceiling in `execute_guarded`: a deeply nested relation cycle
/// also blows the cost estimate, and the depth error names the actual
/// problem. Unparseable queries return `None` — the schema reports the
/// parse error itself.
pub(crate) fn depth_error(query: &str, limit: usize) -> Option<String> {
    let doc = async_graphql::parser::parse_query(query).ok()?;
    let depth = max_depth(&doc);
    (depth > limit)
        .then(|| format!("Query is nested too deep ({depth} levels, maximum is {limit})"))
}

/// Deepest nesting across every operation in the document, ignoring
/// introspection root fields.
pub(crate) fn max_depth(doc: &ExecutableDocument) -> usize {
    let mut memo = HashMap::new();
    let mut deepest = 0;
    let mut visit = |set: &SelectionSet| {
        let mut visiting = Vec::new();
        deepest = deepest.max(selection_depth(
            set,
            &doc.fragments,
            true,
            &mut visiting,
            &mut memo,
        ));
    };
    match &doc.operations {
        DocumentOperations::Single(op) => visit(&op.node.selection_set.node),
        DocumentOperations::Multiple(ops) => {
            for op in ops.values() {
                visit(&op.node.selection_set.node);
            }
        }
    }
    deepest
}

fn selection_depth(
    set: &SelectionSet,
    fragments: &HashMap<Name, Positioned<FragmentDefinition>>,
    at_root: bool,
    visiting: &mut Vec<Name>,
    memo: &mut HashMap<(Name, bool), usize>,
) -> usize {
    let mut deepest = 0;
    for item in &set.items {
        let depth = match &item.node {
            Selection::Field(field) => {
                if at_root && field.node.name.node.starts_with("__") {
                    0
                } else {
                    1 + selection_depth(
                        &field.node.selection_set.node,
                        fragments,
                        false,
                        visiting,
                        memo,
                    )
                }
            }
            Selection::InlineFragment(inline) => selection_depth(
                &inline.node.selection_set.node,
                fragments,
                at_root,
                visiting,
                memo,
            ),
            Selection::FragmentSpread(spread) => {
                let name = &spread.node.fragment_name.node;
                let key = (name.clone(), at_root);
                if let Some(depth) = memo.get(&key) {
                    *depth
                } else if visiting.contains(name) {
                    // A cycle; validation rejects it right after parsing.
                    0
                } else if let Some(def) = fragments.get(name) {
                    visiting.push(name.clone());
                    let depth = selection_depth(
                        &def.node.selection_set.node,
                        fragments,
                        at_root,
                        visiting,
                        memo,
                    );
                    visiting.pop();
                    memo.insert(key, depth);
                    depth
                } else {
                    0
                }
            }
        };
        deepest = deepest.max(depth);
    }
    deepest
}

/// Rough pre-execution cost estimate from the parsed document: expanded
/// field occurrences (aliases and fragment spreads count per site, string
/// literals and argument values never count) scaled by fan-out fields —
/// `{table}List`, `search{Index}`/`search{Index}Page`, and `has_many`
/// relation fields, each of which can return many rows per parent row.
/// Nested fan-out compounds (`list -> has_many -> has_many` multiplies row
/// counts per level), so each fan-out level past the first quadruples the
/// estimate. Deliberately conservative: `@skip`/`@include` are not
/// evaluated, and a nested column sharing a `has_many` relation's name
/// counts as fan-out. Complements, not replaces, the depth/complexity
/// limits enforced by the schema. Unparseable queries estimate 0 — the
/// schema reports the parse error itself.
pub(crate) fn estimate_cost(query: &str, operation_name: Option<&str>, config: &Config) -> u64 {
    let Ok(doc) = async_graphql::parser::parse_query(query) else {
        return 0;
    };
    let fanout = FanoutNames::from_config(config);
    let mut memo = HashMap::new();
    let mut stats = CostStats::default();
    let mut visit = |set: &SelectionSet, memo: &mut HashMap<_, _>| {
        let mut visiting = Vec::new();
        stats.merge(selection_stats(
            set,
            &doc.fragments,
            &fanout,
            true,
            0,
            &mut visiting,
            memo,
        ));
    };
    match &doc.operations {
        DocumentOperations::Single(op) => visit(&op.node.selection_set.node, &mut memo),
        DocumentOperations::Multiple(ops) => {
            // Only the named operation executes; without a name GraphQL
            // validation rejects the document, so counting all is safe.
            let selected: Vec<_> = match operation_name {
                Some(name) => ops
                    .iter()
                    .filter(|(op_name, _)| op_name.as_str() == name)
                    .map(|(_, op)| op)
                    .collect(),
                None => ops.values().collect(),
            };
            for op in selected {
                visit(&op.node.selection_set.node, &mut memo);
            }
        }
    }
    let nesting = 4u64.saturating_pow(stats.max_fanout_depth.saturating_sub(1) as u32);
    stats
        .fields
        .saturating_mul(1 + stats.fanouts)
        .saturating_mul(nesting)
}

/// Field names that return many rows per parent row, derived from config
/// (exact names, never substring matches against the query text).
struct FanoutNames {
    /// Root fields: `{table}List`, `search{Index}`, `search{Index}Page`.
    root: HashSet<String>,
    /// Nested `has_many` relation field names from every table.
    relation: HashSet<String>,
}

impl FanoutNames {
    fn from_config(config: &Config) -> Self {
        let mut root = HashSet::new();
        let mut relation = HashSet::new();
        for (name, table) in &config.tables {
            root.insert(format!("{name}List"));
            root.insert(format!("{name}ListPage"));
            // An aggregate scans the whole in-scope set like a list does.
            root.insert(format!("{name}Aggregate"));
            root.insert(format!("{name}AggregateGroup"));
            for rel in &table.relations {
                if matches!(rel.rel_type, RelationType::HasMany) {
                    relation.insert(rel.name.clone());
                }
            }
        }
        for index in &config.search_indexes {
            let base = format!("search{}", super::util::capitalize_first(&index.index));
            root.insert(format!("{base}Page"));
            root.insert(base);
        }
        Self { root, relation }
    }

    fn is_fanout(&self, field: &str, at_root: bool) -> bool {
        if at_root {
            self.root.contains(field)
        } else {
            self.relation.contains(field)
        }
    }
}

#[derive(Default, Clone, Copy)]
struct CostStats {
    fields: u64,
    fanouts: u64,
    /// Deepest chain of nested fan-out fields on any path (relative to
    /// the selection set these stats describe, so fragment stats memoise).
    max_fanout_depth: u64,
}

impl CostStats {
    fn merge(&mut self, other: CostStats) {
        self.fields = self.fields.saturating_add(other.fields);
        self.fanouts = self.fanouts.saturating_add(other.fanouts);
        self.max_fanout_depth = self.max_fanout_depth.max(other.max_fanout_depth);
    }
}

/// Recursion cap for cost estimation: far above any legitimate depth
/// limit, low enough that adversarial nesting cannot overflow the stack
/// here. Past the cap the estimate saturates, i.e. the query is rejected
/// by the cost ceiling (depth limiting would reject it anyway).
const MAX_COST_RECURSION: usize = 128;

fn selection_stats(
    set: &SelectionSet,
    fragments: &HashMap<Name, Positioned<FragmentDefinition>>,
    fanout: &FanoutNames,
    at_root: bool,
    recursion: usize,
    visiting: &mut Vec<Name>,
    memo: &mut HashMap<(Name, bool), CostStats>,
) -> CostStats {
    if recursion > MAX_COST_RECURSION {
        return CostStats {
            fields: u64::MAX / 4,
            fanouts: 1,
            max_fanout_depth: 1,
        };
    }
    let mut stats = CostStats::default();
    for item in &set.items {
        match &item.node {
            Selection::Field(field) => {
                let is_fanout = fanout.is_fanout(field.node.name.node.as_str(), at_root);
                let mut child = selection_stats(
                    &field.node.selection_set.node,
                    fragments,
                    fanout,
                    false,
                    recursion + 1,
                    visiting,
                    memo,
                );
                child.fields = child.fields.saturating_add(1);
                if is_fanout {
                    child.fanouts = child.fanouts.saturating_add(1);
                    child.max_fanout_depth += 1;
                }
                stats.merge(child);
            }
            Selection::InlineFragment(inline) => {
                stats.merge(selection_stats(
                    &inline.node.selection_set.node,
                    fragments,
                    fanout,
                    at_root,
                    recursion + 1,
                    visiting,
                    memo,
                ));
            }
            Selection::FragmentSpread(spread) => {
                let name = &spread.node.fragment_name.node;
                let key = (name.clone(), at_root);
                if let Some(cached) = memo.get(&key) {
                    stats.merge(*cached);
                } else if visiting.contains(name) {
                    // A cycle; validation rejects it right after parsing.
                } else if let Some(def) = fragments.get(name) {
                    visiting.push(name.clone());
                    let frag_stats = selection_stats(
                        &def.node.selection_set.node,
                        fragments,
                        fanout,
                        at_root,
                        recursion + 1,
                        visiting,
                        memo,
                    );
                    visiting.pop();
                    memo.insert(key, frag_stats);
                    stats.merge(frag_stats);
                }
            }
        }
    }
    stats
}

#[cfg(test)]
mod tests {
    use super::*;

    fn depth_of(query: &str) -> usize {
        max_depth(&async_graphql::parser::parse_query(query).unwrap())
    }

    #[test]
    fn counts_nested_fields_with_root_as_one() {
        assert_eq!(depth_of("{ a }"), 1);
        assert_eq!(depth_of("{ a { b } }"), 2);
        assert_eq!(depth_of("{ a { b { c { d } } } e { f } }"), 4);
    }

    #[test]
    fn follows_inline_and_named_fragments() {
        assert_eq!(depth_of("{ a { ... on T { b { c } } } }"), 3);
        assert_eq!(depth_of("{ a { ...F } } fragment F on T { b { c } }"), 3);
    }

    #[test]
    fn introspection_roots_are_exempt_but_data_fields_beside_them_count() {
        assert_eq!(
            depth_of("{ __schema { types { fields { type { ofType { name } } } } } }"),
            0
        );
        assert_eq!(depth_of("{ __type(name: \"X\") { name } a { b } }"), 2);
        // Exempt even when reached through a fragment on the root.
        assert_eq!(
            depth_of("{ ...Q } fragment Q on Query { __schema { types { name } } }"),
            0
        );
    }

    #[test]
    fn double_underscore_below_the_root_is_not_exempt() {
        assert_eq!(depth_of("{ a { __typename } }"), 2);
    }

    #[test]
    fn fragment_cycles_terminate() {
        let d = depth_of(
            "{ a { ...F } } fragment F on T { b { ...G } } fragment G on T { c { ...F } }",
        );
        assert!(d >= 3);
    }

    #[test]
    fn repeated_fragment_fan_out_stays_fast() {
        // 2^20 paths if expanded naively; memoised it is linear.
        let mut q = String::from("{ a { ...F0 } }");
        for i in 0..20 {
            q.push_str(&format!(
                " fragment F{i} on T {{ x {{ ...F{n} }} y {{ ...F{n} }} }}",
                n = i + 1
            ));
        }
        q.push_str(" fragment F20 on T { leaf }");
        assert_eq!(depth_of(&q), 1 + 20 + 1);
    }

    #[test]
    fn takes_the_deepest_of_multiple_operations() {
        assert_eq!(depth_of("query A { a } query B { a { b { c } } }"), 3);
    }
}
