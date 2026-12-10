//! Executes a [`FallibleAdapter`]: one whose resolvers can report that they failed.

use std::{
    future::{Future, poll_fn},
    iter,
    marker::PhantomData,
    ops::Deref,
    pin::{Pin, pin},
    sync::Arc,
    task::{Context, Poll, Waker},
};

use futures_core::Stream;
use futures_util::stream;
use itertools::Either;

use crate::ir::{EdgeParameters, FieldValue};

use super::{
    AsVertex, FallibleAdapter, ResolveEdgeInfo, ResolveInfo,
    bypass::{bypass, coercion_rows, expand, property_row},
    erasure::{ContextOutcomes, Contexts, Erased, ErasedAdapter, Erasure, Expansion, Neighbors},
};

type Rows<'a, T, E> = Box<dyn Iterator<Item = Result<T, E>> + 'a>;

/// The output of a future that does not suspend.
fn now<F: Future>(future: F) -> F::Output {
    match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(output) => output,
        // Nothing would ever wake the future, so waiting for it would be waiting forever.
        Poll::Pending => unreachable!("a future suspended in a query that only uses iterators"),
    }
}

/// Iterates over a stream that does not suspend.
struct ReadyIterator<S>(S);

impl<S: Stream + Unpin> Iterator for ReadyIterator<S> {
    type Item = S::Item;

    fn next(&mut self) -> Option<S::Item> {
        now(poll_fn(|cx| Pin::new(&mut self.0).poll_next(cx)))
    }
}

/// Erases every stage to a boxed iterator of rows, each of which may have failed with an `E`.
///
/// The failed rows are taken around resolvers and expansions by streams, which the iterators
/// on either side are made into. Nothing suspends, since the adapter supplies only iterators.
pub(super) struct FallibleBoxedIterators<E>(PhantomData<fn() -> E>);

impl<E: 'static> Erasure for FallibleBoxedIterators<E> {
    type Error = E;

    type Stage<'a, T: 'a> = Rows<'a, T, E>;

    fn erase<'a, T: 'a>(iterator: impl Iterator<Item = T> + 'a) -> Self::Stage<'a, T> {
        Box::new(iterator.map(Ok))
    }

    fn map<'a, T: 'a, U: 'a>(
        stage: Self::Stage<'a, T>,
        mut f: impl FnMut(T) -> U + 'a,
    ) -> Self::Stage<'a, U> {
        Box::new(stage.map(move |row| row.map(&mut f)))
    }

    fn filter_map<'a, T: 'a, U: 'a>(
        stage: Self::Stage<'a, T>,
        mut f: impl FnMut(T) -> Option<U> + 'a,
    ) -> Self::Stage<'a, U> {
        Box::new(stage.filter_map(move |row| row.map(&mut f).transpose()))
    }

    fn flat_map<'a, T: 'a, I: IntoIterator<IntoIter: 'a> + 'a>(
        stage: Self::Stage<'a, T>,
        mut f: impl FnMut(T) -> I + 'a,
    ) -> Self::Stage<'a, I::Item> {
        Box::new(stage.flat_map(move |row| match row {
            Ok(row) => Either::Left(f(row).into_iter().map(Ok)),
            Err(error) => Either::Right(iter::once(Err(error))),
        }))
    }

    fn expand<'a, T: 'a, X: Expansion<Neighbor: 'a, Row: 'a> + 'a>(
        stage: Self::Stage<'a, (T, Self::Stage<'a, X::Neighbor>)>,
        f: impl FnMut(T) -> X + 'a,
    ) -> Self::Stage<'a, X::Row> {
        let rows = stage.map(|row| row.map(|(row, neighbors)| (row, stream::iter(neighbors))));
        Box::new(ReadyIterator(expand(stream::iter(rows), f)))
    }

    type Later<'a, T: 'a> = T;

    fn ready<'a, T: 'a>(value: T) -> T {
        value
    }

    fn then<'a, T: 'a, U: 'a>(later: T, f: impl FnOnce(T) -> U + 'a) -> U {
        f(later)
    }

    fn try_map<'a, T: 'a, U: 'a>(
        stage: Self::Stage<'a, T>,
        mut f: impl FnMut(T) -> Result<U, E> + 'a,
    ) -> Self::Stage<'a, U> {
        Box::new(stage.map(move |row| row.and_then(&mut f)))
    }

    fn try_filter_map<'a, T: 'a, U: 'a>(
        stage: Self::Stage<'a, T>,
        mut f: impl FnMut(T) -> Result<Option<U>, E> + 'a,
    ) -> Self::Stage<'a, U> {
        Box::new(stage.filter_map(move |row| row.and_then(&mut f).transpose()))
    }

    fn try_collect<'a, T: 'a>(mut stage: Self::Stage<'a, T>, limit: usize) -> Result<Vec<T>, E> {
        // Like `Iterator::collect`, this allocates for the rows the stage says it will produce.
        // Collecting into a `Result` does not, as the first row may be all there is to collect.
        let mut rows = Vec::with_capacity(stage.size_hint().0.min(limit));
        while rows.len() < limit
            && let Some(row) = stage.next()
        {
            rows.push(row?);
        }
        Ok(rows)
    }

    fn try_fold<'a, T: 'a, A: 'a>(
        stage: Self::Stage<'a, T>,
        mut rows: A,
        mut add: impl FnMut(&mut A, T) + 'a,
    ) -> Result<A, E> {
        for row in stage {
            add(&mut rows, row?);
        }
        Ok(rows)
    }
}

fn rows<'a, T: 'a, E: 'static>(
    rows: impl Iterator<Item = Result<T, E>> + 'a,
) -> Erased<'a, FallibleBoxedIterators<E>, T> {
    let rows: Rows<'a, T, E> = Box::new(rows);
    Erased(rows)
}

/// Runs `resolve` on the contexts of the rows that have not failed.
///
/// The bypass works on streams, which the iterators on either side of it are made into.
fn bypassed<'a, Context: 'a, Outcome: 'a, E: 'a>(
    contexts: Rows<'a, Context, E>,
    resolve: impl FnOnce(
        Box<dyn Iterator<Item = Context> + 'a>,
    ) -> Box<dyn Iterator<Item = Outcome> + 'a>,
) -> impl Iterator<Item = Result<Outcome, E>> + 'a {
    ReadyIterator(bypass(stream::iter(contexts), |contexts| {
        stream::iter(resolve(Box::new(ReadyIterator(contexts))))
    }))
}

/// The fallible adapter behind the pointer `P`, as an [`ErasedAdapter`].
pub(super) struct Fallible<P>(pub(super) P);

impl<'vertex, P> ErasedAdapter<'vertex> for Fallible<P>
where
    P: Deref,
    P::Target: FallibleAdapter<'vertex>,
{
    type Vertex = <P::Target as FallibleAdapter<'vertex>>::Vertex;

    type Erasure = FallibleBoxedIterators<<P::Target as FallibleAdapter<'vertex>>::Error>;

    fn resolve_starting_vertices(
        &self,
        edge_name: &Arc<str>,
        parameters: &EdgeParameters,
        resolve_info: &ResolveInfo,
    ) -> Erased<'vertex, Self::Erasure, Self::Vertex> {
        Erased(self.0.resolve_starting_vertices(edge_name, parameters, resolve_info))
    }

    fn resolve_property<V: AsVertex<Self::Vertex> + 'vertex>(
        &self,
        contexts: Contexts<'vertex, Self, V>,
        type_name: &Arc<str>,
        property_name: &Arc<str>,
        resolve_info: &ResolveInfo,
    ) -> ContextOutcomes<'vertex, Self, FieldValue, V> {
        let outcomes = bypassed(contexts.0, |contexts| {
            self.0.resolve_property(contexts, type_name, property_name, resolve_info)
        });
        rows(outcomes.map(property_row))
    }

    fn resolve_neighbors<V: AsVertex<Self::Vertex> + 'vertex>(
        &self,
        contexts: Contexts<'vertex, Self, V>,
        type_name: &Arc<str>,
        edge_name: &Arc<str>,
        parameters: &EdgeParameters,
        resolve_info: &ResolveEdgeInfo,
    ) -> ContextOutcomes<'vertex, Self, Neighbors<'vertex, Self>, V> {
        rows(bypassed(contexts.0, |contexts| {
            self.0.resolve_neighbors(contexts, type_name, edge_name, parameters, resolve_info)
        }))
    }

    fn resolve_coercion<V: AsVertex<Self::Vertex> + 'vertex>(
        &self,
        contexts: Contexts<'vertex, Self, V>,
        type_name: &Arc<str>,
        coerce_to_type: &Arc<str>,
        resolve_info: &ResolveInfo,
    ) -> ContextOutcomes<'vertex, Self, bool, V> {
        let outcomes = bypassed(contexts.0, |contexts| {
            self.0.resolve_coercion(contexts, type_name, coerce_to_type, resolve_info)
        });
        rows(outcomes.flat_map(coercion_rows))
    }
}
