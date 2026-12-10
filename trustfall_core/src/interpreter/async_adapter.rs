//! Adapters whose resolvers produce [`Stream`]s, for data sources that are awaited.

use std::{
    convert::Infallible,
    fmt::Debug,
    future::{self, Future, poll_fn},
    marker::PhantomData,
    ops::Deref,
    pin::Pin,
    sync::Arc,
    task::Poll,
};

use futures_core::{Stream, ready};
use futures_util::{FutureExt, StreamExt, future::Either, stream};

use crate::ir::{EdgeParameters, FieldValue};

use super::{
    AsVertex, DataContext, ResolveEdgeInfo, ResolveInfo,
    bypass::{bypass, coercion_rows, expand, property_row},
    erasure::{ContextOutcomes, Contexts, Erased, ErasedAdapter, Erasure, Expansion, Neighbors},
};

/// A stream of vertices: what a [`VertexIterator`](super::VertexIterator) is to an [`Adapter`].
///
/// [`Adapter`]: super::Adapter
pub type VertexStream<'vertex, VertexT> = Pin<Box<dyn Stream<Item = VertexT> + 'vertex>>;

/// A stream of contexts: what a [`ContextIterator`](super::ContextIterator) is to an [`Adapter`].
///
/// [`Adapter`]: super::Adapter
pub type ContextStream<'vertex, VertexT> = VertexStream<'vertex, DataContext<VertexT>>;

/// A stream of contexts and their outcomes: what a [`ContextOutcomeIterator`] is to an [`Adapter`].
///
/// [`Adapter`]: super::Adapter
/// [`ContextOutcomeIterator`]: super::ContextOutcomeIterator
pub type ContextOutcomeStream<'vertex, VertexT, OutcomeT> =
    VertexStream<'vertex, (DataContext<VertexT>, OutcomeT)>;

/// An [`Adapter`] whose resolvers produce streams, and so may wait for their data.
///
/// Each method has the contract of the [`Adapter`] method with the same name, with every
/// iterator replaced by a [`Stream`]. In particular, the outcomes of a resolver are still
/// in the order of its contexts, however the work of resolving them is scheduled.
///
/// The streams need no particular async runtime, and are not required to be `Send`.
/// A query's results are in turn a stream that is not `Send`, to be polled on one thread.
///
/// Use [`FallibleAsyncAdapter`] for a data source that can fail, as awaited ones tend to.
///
/// [`Adapter`]: super::Adapter
pub trait AsyncAdapter<'vertex> {
    /// The type of vertices in the dataset this adapter queries.
    /// See [`Adapter::Vertex`](super::Adapter::Vertex).
    type Vertex: Clone + Debug + 'vertex;

    /// Like [`Adapter::resolve_starting_vertices`](super::Adapter::resolve_starting_vertices).
    fn resolve_starting_vertices(
        &self,
        edge_name: &Arc<str>,
        parameters: &EdgeParameters,
        resolve_info: &ResolveInfo,
    ) -> VertexStream<'vertex, Self::Vertex>;

    /// Like [`Adapter::resolve_property`](super::Adapter::resolve_property).
    fn resolve_property<V: AsVertex<Self::Vertex> + 'vertex>(
        &self,
        contexts: ContextStream<'vertex, V>,
        type_name: &Arc<str>,
        property_name: &Arc<str>,
        resolve_info: &ResolveInfo,
    ) -> ContextOutcomeStream<'vertex, V, FieldValue>;

    /// Like [`Adapter::resolve_neighbors`](super::Adapter::resolve_neighbors).
    fn resolve_neighbors<V: AsVertex<Self::Vertex> + 'vertex>(
        &self,
        contexts: ContextStream<'vertex, V>,
        type_name: &Arc<str>,
        edge_name: &Arc<str>,
        parameters: &EdgeParameters,
        resolve_info: &ResolveEdgeInfo,
    ) -> ContextOutcomeStream<'vertex, V, VertexStream<'vertex, Self::Vertex>>;

    /// Like [`Adapter::resolve_coercion`](super::Adapter::resolve_coercion).
    fn resolve_coercion<V: AsVertex<Self::Vertex> + 'vertex>(
        &self,
        contexts: ContextStream<'vertex, V>,
        type_name: &Arc<str>,
        coerce_to_type: &Arc<str>,
        resolve_info: &ResolveInfo,
    ) -> ContextOutcomeStream<'vertex, V, bool>;
}

/// An [`AsyncAdapter`] whose resolvers can fail.
///
/// This is to [`AsyncAdapter`] what [`FallibleAdapter`](super::FallibleAdapter) is to
/// [`Adapter`](super::Adapter): each method reports a failure in place of the item it could not
/// produce, and a failure has the effect on the query that is described there.
/// Every [`AsyncAdapter`] is a [`FallibleAsyncAdapter`] that never fails.
pub trait FallibleAsyncAdapter<'vertex> {
    /// The type of vertices in the dataset this adapter queries.
    /// See [`Adapter::Vertex`](super::Adapter::Vertex).
    type Vertex: Clone + Debug + 'vertex;

    /// What this adapter reports when it fails.
    /// See [`FallibleAdapter::Error`](super::FallibleAdapter::Error).
    type Error: Debug + 'static;

    /// Like [`AsyncAdapter::resolve_starting_vertices`], yielding an `Err` for each vertex
    /// that could not be produced.
    fn resolve_starting_vertices(
        &self,
        edge_name: &Arc<str>,
        parameters: &EdgeParameters,
        resolve_info: &ResolveInfo,
    ) -> VertexStream<'vertex, Result<Self::Vertex, Self::Error>>;

    /// Like [`AsyncAdapter::resolve_property`], with an `Err` as the outcome of each context
    /// whose property value could not be resolved.
    fn resolve_property<V: AsVertex<Self::Vertex> + 'vertex>(
        &self,
        contexts: ContextStream<'vertex, V>,
        type_name: &Arc<str>,
        property_name: &Arc<str>,
        resolve_info: &ResolveInfo,
    ) -> ContextOutcomeStream<'vertex, V, Result<FieldValue, Self::Error>>;

    /// Like [`AsyncAdapter::resolve_neighbors`], with each context's stream of neighbors
    /// yielding an `Err` for each neighbor that could not be produced.
    #[allow(clippy::type_complexity)]
    fn resolve_neighbors<V: AsVertex<Self::Vertex> + 'vertex>(
        &self,
        contexts: ContextStream<'vertex, V>,
        type_name: &Arc<str>,
        edge_name: &Arc<str>,
        parameters: &EdgeParameters,
        resolve_info: &ResolveEdgeInfo,
    ) -> ContextOutcomeStream<'vertex, V, VertexStream<'vertex, Result<Self::Vertex, Self::Error>>>;

    /// Like [`AsyncAdapter::resolve_coercion`], with an `Err` as the outcome of each context
    /// whose vertex could not be checked.
    fn resolve_coercion<V: AsVertex<Self::Vertex> + 'vertex>(
        &self,
        contexts: ContextStream<'vertex, V>,
        type_name: &Arc<str>,
        coerce_to_type: &Arc<str>,
        resolve_info: &ResolveInfo,
    ) -> ContextOutcomeStream<'vertex, V, Result<bool, Self::Error>>;
}

impl<'vertex, T: AsyncAdapter<'vertex>> FallibleAsyncAdapter<'vertex> for T {
    type Vertex = T::Vertex;

    type Error = Infallible;

    fn resolve_starting_vertices(
        &self,
        edge_name: &Arc<str>,
        parameters: &EdgeParameters,
        resolve_info: &ResolveInfo,
    ) -> VertexStream<'vertex, Result<Self::Vertex, Self::Error>> {
        Box::pin(
            AsyncAdapter::resolve_starting_vertices(self, edge_name, parameters, resolve_info)
                .map(Ok),
        )
    }

    fn resolve_property<V: AsVertex<Self::Vertex> + 'vertex>(
        &self,
        contexts: ContextStream<'vertex, V>,
        type_name: &Arc<str>,
        property_name: &Arc<str>,
        resolve_info: &ResolveInfo,
    ) -> ContextOutcomeStream<'vertex, V, Result<FieldValue, Self::Error>> {
        Box::pin(
            AsyncAdapter::resolve_property(self, contexts, type_name, property_name, resolve_info)
                .map(|(context, value)| (context, Ok(value))),
        )
    }

    fn resolve_neighbors<V: AsVertex<Self::Vertex> + 'vertex>(
        &self,
        contexts: ContextStream<'vertex, V>,
        type_name: &Arc<str>,
        edge_name: &Arc<str>,
        parameters: &EdgeParameters,
        resolve_info: &ResolveEdgeInfo,
    ) -> ContextOutcomeStream<'vertex, V, VertexStream<'vertex, Result<Self::Vertex, Self::Error>>>
    {
        Box::pin(
            AsyncAdapter::resolve_neighbors(
                self,
                contexts,
                type_name,
                edge_name,
                parameters,
                resolve_info,
            )
            .map(|(context, neighbors)| {
                let neighbors: VertexStream<'vertex, _> = Box::pin(neighbors.map(Ok));
                (context, neighbors)
            }),
        )
    }

    fn resolve_coercion<V: AsVertex<Self::Vertex> + 'vertex>(
        &self,
        contexts: ContextStream<'vertex, V>,
        type_name: &Arc<str>,
        coerce_to_type: &Arc<str>,
        resolve_info: &ResolveInfo,
    ) -> ContextOutcomeStream<'vertex, V, Result<bool, Self::Error>> {
        Box::pin(
            AsyncAdapter::resolve_coercion(self, contexts, type_name, coerce_to_type, resolve_info)
                .map(|(context, can_coerce)| (context, Ok(can_coerce))),
        )
    }
}

type Rows<'a, T, E> = VertexStream<'a, Result<T, E>>;

/// Erases every stage to a boxed stream of rows, each of which may have failed with an `E`.
///
/// This is the erasure that assumes nothing about the stages: they may suspend at any point.
pub(super) struct BoxedStreams<E>(PhantomData<fn() -> E>);

impl<E: 'static> Erasure for BoxedStreams<E> {
    type Error = E;

    type Stage<'a, T: 'a> = Rows<'a, T, E>;

    fn erase<'a, T: 'a>(iterator: impl Iterator<Item = T> + 'a) -> Self::Stage<'a, T> {
        Box::pin(stream::iter(iterator.map(Ok)))
    }

    fn map<'a, T: 'a, U: 'a>(
        stage: Self::Stage<'a, T>,
        mut f: impl FnMut(T) -> U + 'a,
    ) -> Self::Stage<'a, U> {
        Box::pin(stage.map(move |row| row.map(&mut f)))
    }

    fn filter_map<'a, T: 'a, U: 'a>(
        stage: Self::Stage<'a, T>,
        mut f: impl FnMut(T) -> Option<U> + 'a,
    ) -> Self::Stage<'a, U> {
        Box::pin(stage.filter_map(move |row| future::ready(row.map(&mut f).transpose())))
    }

    fn flat_map<'a, T: 'a, I: IntoIterator<IntoIter: 'a> + 'a>(
        stage: Self::Stage<'a, T>,
        mut f: impl FnMut(T) -> I + 'a,
    ) -> Self::Stage<'a, I::Item> {
        Box::pin(stage.flat_map(move |row| match row {
            Ok(row) => Either::Left(stream::iter(f(row).into_iter().map(Ok))),
            Err(error) => Either::Right(stream::iter([Err(error)])),
        }))
    }

    fn expand<'a, T: 'a, X: Expansion<Neighbor: 'a, Row: 'a> + 'a>(
        stage: Self::Stage<'a, (T, Self::Stage<'a, X::Neighbor>)>,
        f: impl FnMut(T) -> X + 'a,
    ) -> Self::Stage<'a, X::Row> {
        Box::pin(expand(stage, f))
    }

    type Later<'a, T: 'a> = Pin<Box<dyn Future<Output = T> + 'a>>;

    fn ready<'a, T: 'a>(value: T) -> Self::Later<'a, T> {
        Box::pin(future::ready(value))
    }

    fn then<'a, T: 'a, U: 'a>(
        later: Self::Later<'a, T>,
        f: impl FnOnce(T) -> U + 'a,
    ) -> Self::Later<'a, U> {
        Box::pin(later.map(f))
    }

    fn try_collect<'a, T: 'a>(
        stage: Self::Stage<'a, T>,
        limit: usize,
    ) -> Self::Later<'a, Result<Vec<T>, E>> {
        // Like `Iterator::collect`, this allocates for the rows the stage says it will produce.
        let rows = Vec::with_capacity(stage.size_hint().0.min(limit));
        read(stage, rows, move |rows| rows.len() < limit, Vec::push)
    }

    fn try_fold<'a, T: 'a, A: 'a>(
        stage: Self::Stage<'a, T>,
        rows: A,
        add: impl FnMut(&mut A, T) + 'a,
    ) -> Self::Later<'a, Result<A, E>> {
        read(stage, rows, |_| true, add)
    }

    fn try_map<'a, T: 'a, U: 'a>(
        stage: Self::Stage<'a, T>,
        mut f: impl FnMut(T) -> Self::Later<'a, Result<U, E>> + 'a,
    ) -> Self::Stage<'a, U> {
        Box::pin(stage.then(move |row| {
            let row = row.map(&mut f);
            async move {
                match row {
                    Ok(row) => row.await,
                    Err(error) => Err(error),
                }
            }
        }))
    }

    fn try_filter_map<'a, T: 'a, U: 'a>(
        stage: Self::Stage<'a, T>,
        mut f: impl FnMut(T) -> Self::Later<'a, Result<Option<U>, E>> + 'a,
    ) -> Self::Stage<'a, U> {
        Box::pin(stage.filter_map(move |row| {
            let row = row.map(&mut f);
            async move {
                match row {
                    Ok(row) => row.await.transpose(),
                    Err(error) => Some(Err(error)),
                }
            }
        }))
    }
}

/// Adds the rows of the stage to `rows` with `add`, for as long as `more` says to,
/// stopping at the first that failed.
fn read<'a, T: 'a, A: 'a, E: 'a>(
    mut stage: Rows<'a, T, E>,
    mut rows: A,
    mut more: impl FnMut(&A) -> bool + 'a,
    mut add: impl FnMut(&mut A, T) + 'a,
) -> Pin<Box<dyn Future<Output = Result<A, E>> + 'a>> {
    Box::pin(async move {
        // The rows that are ready are read within one poll, rather than one await each.
        poll_fn(|cx| {
            while more(&rows)
                && let Some(row) = ready!(stage.as_mut().poll_next(cx))
            {
                add(&mut rows, row?);
            }
            Poll::Ready(Ok(()))
        })
        .await?;
        Ok(rows)
    })
}

fn rows<'a, T: 'a, E: 'static>(
    rows: impl Stream<Item = Result<T, E>> + 'a,
) -> Erased<'a, BoxedStreams<E>, T> {
    let rows: Rows<'a, T, E> = Box::pin(rows);
    Erased(rows)
}

/// The asynchronous adapter behind the pointer `P`, as an [`ErasedAdapter`].
pub(super) struct Async<P>(pub(super) P);

impl<'vertex, P> ErasedAdapter<'vertex> for Async<P>
where
    P: Deref,
    P::Target: FallibleAsyncAdapter<'vertex>,
{
    type Vertex = <P::Target as FallibleAsyncAdapter<'vertex>>::Vertex;

    type Erasure = BoxedStreams<<P::Target as FallibleAsyncAdapter<'vertex>>::Error>;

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
        let outcomes = bypass(contexts.0, |contexts| {
            self.0.resolve_property(Box::pin(contexts), type_name, property_name, resolve_info)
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
        rows(bypass(contexts.0, |contexts| {
            self.0.resolve_neighbors(
                Box::pin(contexts),
                type_name,
                edge_name,
                parameters,
                resolve_info,
            )
        }))
    }

    fn resolve_coercion<V: AsVertex<Self::Vertex> + 'vertex>(
        &self,
        contexts: Contexts<'vertex, Self, V>,
        type_name: &Arc<str>,
        coerce_to_type: &Arc<str>,
        resolve_info: &ResolveInfo,
    ) -> ContextOutcomes<'vertex, Self, bool, V> {
        let outcomes = bypass(contexts.0, |contexts| {
            self.0.resolve_coercion(Box::pin(contexts), type_name, coerce_to_type, resolve_info)
        });
        rows(outcomes.flat_map(|outcome| stream::iter(coercion_rows(outcome))))
    }
}
