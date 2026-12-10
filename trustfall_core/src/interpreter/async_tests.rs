//! Queries on adapters whose streams suspend produce what they do on adapters that never wait.
//!
//! The asynchronous adapter here is a synchronous one, asked for one outcome at a time,
//! with each answer delayed by a number of suspensions that varies from one to the next.

// The test adapters share their state through `Rc`, as the interpreter allows.
#![allow(clippy::arc_with_non_send_sync)]

use std::{cell::Cell, convert::Infallible, iter, path::Path, rc::Rc, sync::Arc};

use futures_util::{StreamExt, stream};
use itertools::iproduct;
use trustfall_filetests_macros::parameterize;

use crate::{
    interpreter::{
        AsVertex, AsyncAdapter, ContextIterator, ContextOutcomeStream, ContextStream,
        FallibleAdapter, FallibleAsyncAdapter, ResolveEdgeInfo, ResolveInfo, VertexStream,
        bypass::tests::{Suspend, collect},
        execution::{interpret_ir, interpret_ir_async, try_interpret_ir, try_interpret_ir_async},
        fallible_tests::{Arguments, Fault, FaultyAdapter, Row, corpus_query, fails},
    },
    ir::{EdgeParameters, FieldValue, IndexedQuery},
    numbers_interpreter::NumbersAdapter,
};

/// A source of delays that differ from one use to the next, so that work started
/// in one order completes in another.
#[derive(Clone)]
struct Delays(Rc<Cell<u64>>);

impl Delays {
    fn next(&self) -> Suspend {
        let state =
            self.0.get().wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        self.0.set(state);
        Suspend((state >> 60) % 4)
    }

    /// The items, each produced after a delay.
    fn delayed<'a, T: 'a>(self, items: impl Iterator<Item = T> + 'a) -> VertexStream<'a, T> {
        Box::pin(stream::iter(items).then(move |item| {
            let delay = self.next();
            async move {
                delay.await;
                item
            }
        }))
    }
}

struct OneAtATime<A> {
    inner: Rc<A>,
    delays: Delays,
    /// How many contexts a resolver works on at once. Their outcomes are still in order.
    concurrency: usize,
}

impl<A> OneAtATime<A> {
    /// Resolves each context by itself with the synchronous `resolve`, each after a delay
    /// of its own, working on several of them at once.
    fn resolve<'a, V: 'a, O: 'a>(
        &self,
        contexts: ContextStream<'a, V>,
        resolve: impl Fn(ContextIterator<'a, V>) -> Box<dyn Iterator<Item = O> + 'a> + 'a,
    ) -> VertexStream<'a, O> {
        let delays = self.delays.clone();
        Box::pin(
            contexts
                .map(move |context| {
                    let outcome = resolve(Box::new(iter::once(context)))
                        .next()
                        .expect("an outcome for the context");
                    let delay = delays.next();
                    async move {
                        delay.await;
                        outcome
                    }
                })
                .buffered(self.concurrency),
        )
    }
}

impl<'a, A: FallibleAdapter<'a> + 'a> FallibleAsyncAdapter<'a> for OneAtATime<A> {
    type Vertex = A::Vertex;
    type Error = A::Error;

    fn resolve_starting_vertices(
        &self,
        edge_name: &Arc<str>,
        parameters: &EdgeParameters,
        resolve_info: &ResolveInfo,
    ) -> VertexStream<'a, Result<Self::Vertex, Self::Error>> {
        self.delays.clone().delayed(self.inner.resolve_starting_vertices(
            edge_name,
            parameters,
            resolve_info,
        ))
    }

    fn resolve_property<V: AsVertex<Self::Vertex> + 'a>(
        &self,
        contexts: ContextStream<'a, V>,
        type_name: &Arc<str>,
        property_name: &Arc<str>,
        resolve_info: &ResolveInfo,
    ) -> ContextOutcomeStream<'a, V, Result<FieldValue, Self::Error>> {
        let inner = self.inner.clone();
        let (type_name, property_name) = (type_name.clone(), property_name.clone());
        let resolve_info = resolve_info.clone();
        self.resolve(contexts, move |context| {
            inner.resolve_property(context, &type_name, &property_name, &resolve_info)
        })
    }

    fn resolve_neighbors<V: AsVertex<Self::Vertex> + 'a>(
        &self,
        contexts: ContextStream<'a, V>,
        type_name: &Arc<str>,
        edge_name: &Arc<str>,
        parameters: &EdgeParameters,
        resolve_info: &ResolveEdgeInfo,
    ) -> ContextOutcomeStream<'a, V, VertexStream<'a, Result<Self::Vertex, Self::Error>>> {
        let (inner, delays) = (self.inner.clone(), self.delays.clone());
        let (type_name, edge_name) = (type_name.clone(), edge_name.clone());
        let (parameters, resolve_info) = (parameters.clone(), resolve_info.clone());
        self.resolve(contexts, move |context| {
            let delays = delays.clone();
            Box::new(
                inner
                    .resolve_neighbors(context, &type_name, &edge_name, &parameters, &resolve_info)
                    .map(move |(context, neighbors)| (context, delays.clone().delayed(neighbors))),
            )
        })
    }

    fn resolve_coercion<V: AsVertex<Self::Vertex> + 'a>(
        &self,
        contexts: ContextStream<'a, V>,
        type_name: &Arc<str>,
        coerce_to_type: &Arc<str>,
        resolve_info: &ResolveInfo,
    ) -> ContextOutcomeStream<'a, V, Result<bool, Self::Error>> {
        let inner = self.inner.clone();
        let (type_name, coerce_to_type) = (type_name.clone(), coerce_to_type.clone());
        let resolve_info = resolve_info.clone();
        self.resolve(contexts, move |context| {
            inner.resolve_coercion(context, &type_name, &coerce_to_type, &resolve_info)
        })
    }
}

/// The results of the query on `adapter`, asked for one outcome at a time by streams that suspend.
pub(super) fn suspending_results(
    adapter: FaultyAdapter,
    query: &Arc<IndexedQuery>,
    arguments: &Arguments,
) -> Vec<Result<Row, Fault>> {
    let suspending = Arc::new(OneAtATime {
        inner: Rc::new(adapter),
        delays: Delays(Rc::new(Cell::new(0))),
        concurrency: 3,
    });
    collect(try_interpret_ir_async(suspending, query.clone(), arguments.clone()).unwrap())
}

/// An adapter that never fails, as an [`AsyncAdapter`].
struct Unfailing<A>(A);

impl<'a, A: FallibleAsyncAdapter<'a, Error = Infallible>> AsyncAdapter<'a> for Unfailing<A> {
    type Vertex = A::Vertex;

    fn resolve_starting_vertices(
        &self,
        edge_name: &Arc<str>,
        parameters: &EdgeParameters,
        resolve_info: &ResolveInfo,
    ) -> VertexStream<'a, Self::Vertex> {
        let vertices = self.0.resolve_starting_vertices(edge_name, parameters, resolve_info);
        Box::pin(vertices.map(|Ok(vertex)| vertex))
    }

    fn resolve_property<V: AsVertex<Self::Vertex> + 'a>(
        &self,
        contexts: ContextStream<'a, V>,
        type_name: &Arc<str>,
        property_name: &Arc<str>,
        resolve_info: &ResolveInfo,
    ) -> ContextOutcomeStream<'a, V, FieldValue> {
        let outcomes = self.0.resolve_property(contexts, type_name, property_name, resolve_info);
        Box::pin(outcomes.map(|(context, Ok(value))| (context, value)))
    }

    fn resolve_neighbors<V: AsVertex<Self::Vertex> + 'a>(
        &self,
        contexts: ContextStream<'a, V>,
        type_name: &Arc<str>,
        edge_name: &Arc<str>,
        parameters: &EdgeParameters,
        resolve_info: &ResolveEdgeInfo,
    ) -> ContextOutcomeStream<'a, V, VertexStream<'a, Self::Vertex>> {
        let outcomes =
            self.0.resolve_neighbors(contexts, type_name, edge_name, parameters, resolve_info);
        Box::pin(outcomes.map(|(context, neighbors)| {
            let neighbors: VertexStream<'a, _> = Box::pin(neighbors.map(|Ok(vertex)| vertex));
            (context, neighbors)
        }))
    }

    fn resolve_coercion<V: AsVertex<Self::Vertex> + 'a>(
        &self,
        contexts: ContextStream<'a, V>,
        type_name: &Arc<str>,
        coerce_to_type: &Arc<str>,
        resolve_info: &ResolveInfo,
    ) -> ContextOutcomeStream<'a, V, bool> {
        let outcomes = self.0.resolve_coercion(contexts, type_name, coerce_to_type, resolve_info);
        Box::pin(outcomes.map(|(context, Ok(can_coerce))| (context, can_coerce)))
    }
}

/// For every test query, with and without failures: whenever its streams suspend, and however
/// many contexts its resolvers work on at once, the results are those of the synchronous run.
///
/// That includes each failure being reported in the same place, although a resolver
/// working on several contexts has by then pulled the rows after it.
#[parameterize("trustfall_core/test_data/tests/valid_queries")]
fn suspending_adapter_produces_synchronous_results(base: &Path, stem: &str) {
    let (query, arguments) = corpus_query(base, stem);

    for (seed, failing, concurrency) in iproduct!(0..4, [false, true], [1, 3]) {
        let adapter = || FaultyAdapter::new(move |fault| failing && fails(seed)(fault));
        let expected: Vec<_> =
            try_interpret_ir(Arc::new(adapter()), query.clone(), arguments.clone())
                .unwrap()
                .collect();

        let suspending = Arc::new(OneAtATime {
            inner: Rc::new(adapter()),
            delays: Delays(Rc::new(Cell::new(seed.into()))),
            concurrency,
        });
        let results = try_interpret_ir_async(suspending, query.clone(), arguments.clone()).unwrap();
        assert_eq!(collect(results), expected);
    }

    // An `AsyncAdapter` runs as a `FallibleAsyncAdapter` that never fails.
    let expected: Vec<_> =
        interpret_ir(Arc::new(NumbersAdapter::new()), query.clone(), arguments.clone())
            .unwrap()
            .collect();
    let suspending = Arc::new(Unfailing(OneAtATime {
        inner: Rc::new(NumbersAdapter::new()),
        delays: Delays(Rc::new(Cell::new(0))),
        concurrency: 3,
    }));
    assert_eq!(collect(interpret_ir_async(suspending, query, arguments).unwrap()), expected);
}
