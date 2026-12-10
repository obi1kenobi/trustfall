//! What a query produces when its adapter fails.
//!
//! The adapter here is [`NumbersAdapter`] with failures injected. A failure is chosen by what
//! was being resolved and never by when, so that the same items fail however the query is run.
//!
//! The tests with a query in them each pin down one decision about what a failure means,
//! as exact output. [`failures_only_replace_results`] then holds every test query to the rules
//! that those decisions have in common.

// The test adapter shares its records with the test through `Rc`, as the interpreter allows.
#![allow(clippy::arc_with_non_send_sync)]

use std::{
    cell::RefCell,
    collections::BTreeMap,
    fs,
    hash::{DefaultHasher, Hash, Hasher},
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
};

use trustfall_filetests_macros::parameterize;

use crate::{
    frontend::parse,
    interpreter::{
        Adapter, AsVertex, ContextIterator, ContextOutcomeIterator, FallibleAdapter,
        ResolveEdgeInfo, ResolveInfo, VertexIterator,
        execution::{interpret_ir, try_interpret_ir},
    },
    ir::{EdgeParameters, FieldValue, IndexedQuery},
    numbers_interpreter::{NumbersAdapter, NumbersVertex},
    test_types::TestIRQueryResult,
};

pub(super) type Row = BTreeMap<Arc<str>, FieldValue>;

/// Something the adapter was asked for, identified by the number of the vertex involved.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum Fault {
    StartingVertex(i64),
    Property(i64, Arc<str>),
    /// Looking up the neighbors of this number.
    Edge(i64, Arc<str>),
    /// Producing this number as a neighbor.
    Neighbor(i64, Arc<str>),
    Coercion(i64, Arc<str>),
}

fn number(vertex: &NumbersVertex) -> i64 {
    let debug = format!("{vertex:?}");
    let digits: String = debug
        .chars()
        .skip_while(|c| !c.is_ascii_digit() && *c != '-')
        .take_while(|c| c.is_ascii_digit() || *c == '-')
        .collect();
    digits.parse().expect("not a number vertex")
}

#[derive(Clone)]
struct Faults {
    fails: Rc<dyn Fn(&Fault) -> bool>,
    /// The failures that the adapter has reported.
    reported: Rc<RefCell<Vec<Fault>>>,
}

impl Faults {
    fn check<T>(&self, fault: Fault, item: T) -> Result<T, Fault> {
        if (self.fails)(&fault) {
            self.reported.borrow_mut().push(fault.clone());
            Err(fault)
        } else {
            Ok(item)
        }
    }
}

pub(super) struct FaultyAdapter {
    inner: NumbersAdapter,
    faults: Faults,
    /// Whether each resolver resolves all of its contexts before returning any outcome.
    eager: bool,
    /// The numbers whose properties the adapter has been asked for.
    property_requests: Rc<RefCell<Vec<i64>>>,
}

impl FaultyAdapter {
    pub(super) fn new(fails: impl Fn(&Fault) -> bool + 'static) -> Self {
        Self {
            inner: NumbersAdapter::new(),
            faults: Faults { fails: Rc::new(fails), reported: Default::default() },
            eager: false,
            property_requests: Default::default(),
        }
    }

    fn outcomes<'a, T: 'a>(
        &self,
        outcomes: impl Iterator<Item = T> + 'a,
    ) -> Box<dyn Iterator<Item = T> + 'a> {
        if self.eager {
            Box::new(outcomes.collect::<Vec<_>>().into_iter())
        } else {
            Box::new(outcomes)
        }
    }
}

impl<'a> FallibleAdapter<'a> for FaultyAdapter {
    type Vertex = NumbersVertex;
    type Error = Fault;

    fn resolve_starting_vertices(
        &self,
        edge_name: &Arc<str>,
        parameters: &EdgeParameters,
        resolve_info: &ResolveInfo,
    ) -> VertexIterator<'a, Result<Self::Vertex, Self::Error>> {
        let faults = self.faults.clone();
        Box::new(
            Adapter::resolve_starting_vertices(&self.inner, edge_name, parameters, resolve_info)
                .map(move |vertex| faults.check(Fault::StartingVertex(number(&vertex)), vertex)),
        )
    }

    fn resolve_property<V: AsVertex<Self::Vertex> + 'a>(
        &self,
        contexts: ContextIterator<'a, V>,
        type_name: &Arc<str>,
        property_name: &Arc<str>,
        resolve_info: &ResolveInfo,
    ) -> ContextOutcomeIterator<'a, V, Result<FieldValue, Self::Error>> {
        let faults = self.faults.clone();
        let requests = self.property_requests.clone();
        let property = property_name.clone();
        self.outcomes(
            Adapter::resolve_property(
                &self.inner,
                contexts,
                type_name,
                property_name,
                resolve_info,
            )
            .map(move |(context, value)| {
                let value = match context.active_vertex::<NumbersVertex>().map(number) {
                    None => Ok(value),
                    Some(number) => {
                        requests.borrow_mut().push(number);
                        faults.check(Fault::Property(number, property.clone()), value)
                    }
                };
                (context, value)
            }),
        )
    }

    fn resolve_neighbors<V: AsVertex<Self::Vertex> + 'a>(
        &self,
        contexts: ContextIterator<'a, V>,
        type_name: &Arc<str>,
        edge_name: &Arc<str>,
        parameters: &EdgeParameters,
        resolve_info: &ResolveEdgeInfo,
    ) -> ContextOutcomeIterator<'a, V, VertexIterator<'a, Result<Self::Vertex, Self::Error>>> {
        let faults = self.faults.clone();
        let edge = edge_name.clone();
        self.outcomes(
            Adapter::resolve_neighbors(
                &self.inner,
                contexts,
                type_name,
                edge_name,
                parameters,
                resolve_info,
            )
            .map(move |(context, neighbors)| {
                let source = context.active_vertex::<NumbersVertex>().map(number);
                let lookup = match source {
                    None => Ok(()),
                    Some(number) => faults.check(Fault::Edge(number, edge.clone()), ()),
                };
                let neighbors: VertexIterator<'a, Result<NumbersVertex, Fault>> = match lookup {
                    Err(fault) => Box::new(std::iter::once(Err(fault))),
                    Ok(()) => {
                        let faults = faults.clone();
                        let edge = edge.clone();
                        Box::new(neighbors.map(move |vertex| {
                            faults.check(Fault::Neighbor(number(&vertex), edge.clone()), vertex)
                        }))
                    }
                };
                (context, neighbors)
            }),
        )
    }

    fn resolve_coercion<V: AsVertex<Self::Vertex> + 'a>(
        &self,
        contexts: ContextIterator<'a, V>,
        type_name: &Arc<str>,
        coerce_to_type: &Arc<str>,
        resolve_info: &ResolveInfo,
    ) -> ContextOutcomeIterator<'a, V, Result<bool, Self::Error>> {
        let faults = self.faults.clone();
        let coerce_to = coerce_to_type.clone();
        self.outcomes(
            Adapter::resolve_coercion(
                &self.inner,
                contexts,
                type_name,
                coerce_to_type,
                resolve_info,
            )
            .map(move |(context, can_coerce)| {
                let can_coerce = match context.active_vertex::<NumbersVertex>().map(number) {
                    None => Ok(can_coerce),
                    Some(number) => {
                        faults.check(Fault::Coercion(number, coerce_to.clone()), can_coerce)
                    }
                };
                (context, can_coerce)
            }),
        )
    }
}

pub(super) type Arguments = Arc<BTreeMap<Arc<str>, FieldValue>>;

fn run(
    adapter: FaultyAdapter,
    query: &Arc<IndexedQuery>,
    arguments: &Arguments,
) -> Vec<Result<Row, Fault>> {
    try_interpret_ir(Arc::new(adapter), query.clone(), arguments.clone()).unwrap().collect()
}

fn numbers_query(query: &str) -> Arc<IndexedQuery> {
    parse(NumbersAdapter::new().schema(), query).unwrap()
}

fn row<const N: usize>(fields: [(&str, FieldValue); N]) -> Result<Row, Fault> {
    Ok(fields.into_iter().map(|(name, value)| (name.into(), value)).collect())
}

/// Runs the query with the given failures, lazily, eagerly, and with the `async` feature
/// on streams that suspend. None of these may differ.
fn results_with_arguments<const N: usize>(
    query: &str,
    arguments: [(&str, FieldValue); N],
    faults: impl IntoIterator<Item = Fault>,
) -> Vec<Result<Row, Fault>> {
    let query = numbers_query(query);
    let arguments = Arc::new(arguments.into_iter().map(|(name, v)| (name.into(), v)).collect());
    let faults: Rc<[Fault]> = faults.into_iter().collect();
    let adapter = || {
        let faults = faults.clone();
        FaultyAdapter::new(move |fault| faults.contains(fault))
    };

    let lazy = run(adapter(), &query, &arguments);
    let eager = run(FaultyAdapter { eager: true, ..adapter() }, &query, &arguments);
    assert_eq!(lazy, eager);
    #[cfg(feature = "async")]
    assert_eq!(super::async_tests::suspending_results(adapter(), &query, &arguments), lazy);
    lazy
}

fn results(query: &str, faults: impl IntoIterator<Item = Fault>) -> Vec<Result<Row, Fault>> {
    results_with_arguments(query, [], faults)
}

#[test]
fn failures_of_every_kind_stand_where_their_results_would_have() {
    // Of the numbers from 4 to 10, the composite ones are 4, 6, 8, 9 and 10.
    // Their prime factors are [2], [2, 3], [2], [3] and [2, 5].
    let faults = [
        Fault::StartingVertex(5),
        Fault::Coercion(7, "Composite".into()),
        Fault::Property(8, "name".into()),
        Fault::Neighbor(3, "primeFactor".into()),
        // The factor 5 of 10. The starting vertex 5 has failed before its value is needed.
        Fault::Property(5, "value".into()),
    ];
    let [starting_vertex, coercion, filter, neighbor, output] = faults.clone().map(Err);
    let factor =
        |value: i64, factor: i64| row([("value", value.into()), ("factor", factor.into())]);

    assert_eq!(
        results(
            r#"
{
    Number(min: 4, max: 10) {
        ... on Composite {
            name @filter(op: "is_not_null")
            value @output

            primeFactor {
                factor: value @output
            }
        }
    }
}"#,
            faults,
        ),
        [
            factor(4, 2),
            starting_vertex,
            factor(6, 2),
            neighbor.clone(),
            coercion,
            filter,
            neighbor,
            factor(10, 2),
            output,
        ],
    );
}

#[test]
fn failed_row_is_reached_no_sooner_and_resolved_no_further_than_other_rows() {
    let query = numbers_query(
        r#"
{
    Number(min: 1, max: 5) {
        value @output
    }
}"#,
    );
    let faults = [Fault::StartingVertex(3), Fault::StartingVertex(4)];
    let adapter = FaultyAdapter::new(move |fault| faults.contains(fault));
    let reported = adapter.faults.reported.clone();
    let property_requests = adapter.property_requests.clone();
    let [third, fourth] = [Fault::StartingVertex(3), Fault::StartingVertex(4)];

    let mut rows = try_interpret_ir(Arc::new(adapter), query, Arguments::default()).unwrap();
    assert_eq!(rows.next(), Some(row([("value", 1.into())])));
    assert_eq!(rows.next(), Some(row([("value", 2.into())])));
    assert_eq!(*reported.borrow(), []);

    // Finding a vertex to resolve next is not a reason to go past the failed one.
    assert_eq!(rows.next(), Some(Err(third.clone())));
    assert_eq!(*reported.borrow(), [third]);

    assert_eq!(rows.collect::<Vec<_>>(), [Err(fourth), row([("value", 5.into())])]);
    assert_eq!(*property_requests.borrow(), [1, 2, 5]);
}

#[test]
fn failed_filter_fails_the_result_it_would_have_discarded() {
    // 21 has no name. Its result is not left out, as the filter never found that out.
    let fault = Fault::Property(21, "name".into());

    assert_eq!(
        results(
            r#"
{
    Number(min: 19, max: 21) {
        name @filter(op: "is_not_null")
        value @output
    }
}"#,
            [fault.clone()],
        ),
        [row([("value", 19.into())]), row([("value", 20.into())]), Err(fault)],
    );
}

#[test]
fn failed_edge_lookup_fails_once_and_failed_neighbor_fails_only_its_own_result() {
    // The multiples of 2 are 4 and 6, none of which were found. Those of 3 are 6 and 9.
    let lookup = Fault::Edge(2, "multiple".into());
    let neighbor = Fault::Neighbor(9, "multiple".into());

    assert_eq!(
        results(
            r#"
{
    Number(min: 2, max: 3) {
        value @output

        multiple(max: 3) {
            multiple: value @output
        }
    }
}"#,
            [lookup.clone(), neighbor.clone()],
        ),
        [Err(lookup), row([("value", 3.into()), ("multiple", 6.into())]), Err(neighbor)],
    );
}

#[test]
fn failed_neighbor_of_optional_edge_is_not_a_missing_edge() {
    // 0 has no predecessor, and gets a `null` for it. 1 has one that failed, and must not.
    let fault = Fault::Neighbor(0, "predecessor".into());

    assert_eq!(
        results(
            r#"
{
    Number(min: 0, max: 2) {
        value @output

        predecessor @optional {
            predecessor: value @output
        }
    }
}"#,
            [fault.clone()],
        ),
        [
            row([("value", 0.into()), ("predecessor", FieldValue::Null)]),
            Err(fault),
            row([("value", 2.into()), ("predecessor", 1.into())]),
        ],
    );
}

const FOLDED_MULTIPLES: &str = r#"
{
    Number(min: 2, max: 3) {
        value @output

        multiple(max: 4) @fold
                         @transform(op: "count")
                         @output(name: "count") {
            multiples: value @output
        }
    }
}"#;

fn folded_multiples_of_two() -> Result<Row, Fault> {
    row([
        ("value", 2.into()),
        ("count", FieldValue::Uint64(3)),
        ("multiples", vec![4, 6, 8].into()),
    ])
}

#[test]
fn failed_fold_elements_fail_the_result_with_the_fold_once() {
    // Both are multiples of 3 only. The fold has failed by the first, and ends there.
    let faults = [Fault::Neighbor(9, "multiple".into()), Fault::Neighbor(12, "multiple".into())];
    let [first, _] = faults.clone();

    assert_eq!(results(FOLDED_MULTIPLES, faults), [folded_multiples_of_two(), Err(first)]);
}

#[test]
fn failed_outputs_of_fold_elements_fail_the_result_with_the_fold_once() {
    let faults = [Fault::Property(9, "value".into()), Fault::Property(12, "value".into())];
    let [first, _] = faults.clone();

    assert_eq!(results(FOLDED_MULTIPLES, faults), [folded_multiples_of_two(), Err(first)]);
}

#[test]
fn failure_in_nested_fold_fails_the_result_with_the_outermost_fold() {
    // The only such multiple of 2 is 4, whose multiples are 4 and 8.
    // The only one of 3 is 6, whose multiples are 6 and 12.
    let fault = Fault::Neighbor(8, "multiple".into());

    assert_eq!(
        results(
            r#"
{
    Number(min: 2, max: 3) {
        value @output

        multiple(max: 2) @fold {
            multiple(max: 2) @fold {
                multiples: value @output
            }
        }
    }
}"#,
            [fault.clone()],
        ),
        [Err(fault), row([("value", 3.into()), ("multiples", vec![vec![6, 12]].into())])],
    );
}

#[test]
fn fold_discarded_for_its_size_fails_only_if_an_element_needed_to_decide_that_did() {
    // The multiples of 2 are 4, 6, 8 and 10. Finding the second is enough to tell
    // that there are too many, so the ones after it are never asked for.
    let query = r#"
{
    Two {
        value @output

        multiple(max: 5) @fold
                         @transform(op: "count")
                         @filter(op: "<=", value: ["$most"])
    }
}"#;
    let arguments = [("most", FieldValue::Int64(1))];
    let (second, third) =
        (Fault::Neighbor(6, "multiple".into()), Fault::Neighbor(8, "multiple".into()));

    assert_eq!(results_with_arguments(query, arguments.clone(), [third]), []);
    assert_eq!(results_with_arguments(query, arguments, [second.clone()]), [Err(second)]);
}

#[test]
fn fold_kept_for_its_size_fails_only_if_an_element_needed_to_decide_that_did() {
    // Finding two multiples of 2, which are 4 and 6, is enough to tell
    // that there are enough, so the ones after them are never asked for.
    let query = r#"
{
    Two {
        value @output

        multiple(max: 5) @fold
                         @transform(op: "count")
                         @filter(op: ">=", value: ["$least"])
    }
}"#;
    let arguments = [("least", FieldValue::Int64(2))];
    let (second, third) =
        (Fault::Neighbor(6, "multiple".into()), Fault::Neighbor(8, "multiple".into()));

    assert_eq!(
        results_with_arguments(query, arguments.clone(), [third]),
        [row([("value", 2.into())])],
    );
    assert_eq!(results_with_arguments(query, arguments, [second.clone()]), [Err(second)]);
}

const SUCCESSORS: &str = r#"
{
    Two {
        successor @recurse(depth: 2) {
            value @output
        }
    }
}"#;

#[test]
fn failed_first_neighbor_in_recursion_follows_the_vertex_it_neighbors() {
    let fault = Fault::Neighbor(3, "successor".into());

    assert_eq!(results(SUCCESSORS, [fault.clone()]), [row([("value", 2.into())]), Err(fault)]);
}

#[test]
fn failed_neighbor_deeper_in_recursion_follows_the_vertices_before_it() {
    let fault = Fault::Neighbor(4, "successor".into());

    assert_eq!(
        results(SUCCESSORS, [fault.clone()]),
        [row([("value", 2.into())]), row([("value", 3.into())]), Err(fault)],
    );
}

#[test]
fn failed_later_neighbor_in_recursion_follows_its_siblings() {
    // The divisors of 4 are 1 and 2.
    let fault = Fault::Neighbor(2, "divisor".into());

    assert_eq!(
        results(
            r#"
{
    Four {
        divisor @recurse(depth: 1) {
            value @output
        }
    }
}"#,
            [fault.clone()],
        ),
        [row([("value", 4.into())]), row([("value", 1.into())]), Err(fault)],
    );
}

#[test]
fn vertex_that_fails_to_coerce_in_recursion_is_kept_but_not_recursed_from() {
    // Recursing from a divisor of 12 first requires coercing it to `Composite`.
    // Of its divisors, 4 and 6 are composite, and have divisors of their own.
    let fault = Fault::Coercion(4, "Composite".into());
    let divisor = |value: i64| row([("base", 12.into()), ("value", value.into())]);

    assert_eq!(
        results(
            r#"
{
    Number(min: 12, max: 12) {
        ... on Composite {
            base: value @output

            divisor @recurse(depth: 2) {
                value @output
            }
        }
    }
}"#,
            [fault.clone()],
        ),
        [
            divisor(12),
            divisor(1),
            divisor(2),
            divisor(3),
            divisor(4),
            Err(fault),
            divisor(6),
            divisor(1),
            divisor(2),
            divisor(3),
        ],
    );
}

/// The query and arguments of a test in `test_data/tests/valid_queries`.
pub(super) fn corpus_query(base: &Path, stem: &str) -> (Arc<IndexedQuery>, Arguments) {
    let mut path = PathBuf::from(base);
    path.push(format!("{stem}.ir.ron"));
    let test_query: TestIRQueryResult = ron::from_str(&fs::read_to_string(path).unwrap()).unwrap();
    let test_query = test_query.unwrap();
    assert_eq!(test_query.schema_name, "numbers");

    let arguments = test_query.arguments.into_iter().map(|(name, v)| (name.into(), v)).collect();
    (Arc::new(test_query.ir_query.try_into().unwrap()), Arc::new(arguments))
}

/// Fails an arbitrary share of everything an adapter is asked for: from half of it
/// for `seed` 0, which leaves little of a query to run, to a sixteenth of it for `seed` 3.
pub(super) fn fails(seed: u32) -> impl Fn(&Fault) -> bool + Copy {
    move |fault| {
        let mut hasher = DefaultHasher::new();
        (seed, fault).hash(&mut hasher);
        hasher.finish().is_multiple_of(2 << seed)
    }
}

/// In every test query, an adapter that could fail and does not produces the same results
/// as one that cannot. With arbitrary failures:
/// - A result is only ever replaced by an error: none is changed, reordered or invented,
///   and none is left out before the first error, where nothing has failed yet.
/// - The errors are the failures that the adapter reported, each produced once.
/// - None of that depends on how many contexts a resolver pulls before it returns outcomes.
#[parameterize("trustfall_core/test_data/tests/valid_queries")]
fn failures_only_replace_results(base: &Path, stem: &str) {
    let (query, arguments) = corpus_query(base, stem);
    let all: Vec<Row> =
        interpret_ir(Arc::new(NumbersAdapter::new()), query.clone(), arguments.clone())
            .unwrap()
            .collect();

    let unfailing = run(FaultyAdapter::new(|_| false), &query, &arguments);
    assert!(unfailing.iter().map(Result::as_ref).eq(all.iter().map(Ok)));

    for seed in 0..4 {
        let lazy = FaultyAdapter::new(fails(seed));
        let reported = lazy.faults.reported.clone();
        let rows = run(lazy, &query, &arguments);

        let eager = FaultyAdapter { eager: true, ..FaultyAdapter::new(fails(seed)) };
        assert_eq!(rows, run(eager, &query, &arguments));

        let before_first_error = rows.iter().take_while(|row| row.is_ok()).count();
        assert!(rows.iter().flatten().take(before_first_error).eq(&all[..before_first_error]));

        // Whether the results can be made from `all` by leaving some of its rows out.
        let mut remaining = all.iter();
        let results_are_in_order =
            rows.iter().flatten().all(|row| remaining.any(|candidate| candidate == row));
        assert!(results_are_in_order, "{rows:#?}\nis not part of\n{all:#?}");

        // Unlike the eager adapter, the lazy one resolves nothing until it is asked to, and it
        // is not asked for anything once a result is known to have failed. So every failure
        // that it reports must reach the results. That it is asked for nothing the query
        // does not need is for the tests of each decision, and the traces, to show.
        let mut errors: Vec<Fault> = rows.into_iter().filter_map(Result::err).collect();
        let mut reported = reported.take();
        errors.sort();
        reported.sort();
        assert_eq!(errors, reported);
    }
}
