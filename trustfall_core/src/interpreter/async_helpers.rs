//! Helpers for implementing the resolvers of [`AsyncAdapter`] and [`FallibleAsyncAdapter`].
//!
//! They mirror the helpers for [`Adapter`](super::Adapter) in [`helpers`](super::helpers),
//! which is why they are in a module of their own: they share the names.
//!
//! Each takes a function from a vertex to a future, and a number of those futures to run
//! at once. The outcomes are in the order of the contexts however many that is,
//! so the number only bounds how much is asked of the data source at any one time.
//!
//! [`AsyncAdapter`]: super::AsyncAdapter
//! [`FallibleAsyncAdapter`]: super::FallibleAsyncAdapter

use std::{fmt::Debug, future::Future, num::NonZeroUsize};

use futures_util::{StreamExt, stream};

use crate::ir::FieldValue;

use super::{AsVertex, ContextOutcomeStream, ContextStream, VertexStream};

/// Resolves each context with the future that `resolver` makes of its vertex,
/// or with `absent()` when it has no vertex.
fn resolve_with<'vertex, Vertex, V, Outcome, Fut>(
    contexts: ContextStream<'vertex, V>,
    concurrency: NonZeroUsize,
    absent: impl Fn() -> Outcome + 'vertex,
    mut resolver: impl FnMut(Vertex) -> Fut + 'vertex,
) -> ContextOutcomeStream<'vertex, V, Outcome>
where
    Vertex: Debug + Clone + 'vertex,
    V: AsVertex<Vertex> + 'vertex,
    Outcome: 'vertex,
    Fut: Future<Output = Outcome> + 'vertex,
{
    Box::pin(
        contexts
            .map(move |ctx| {
                // The future is made here, in the order of the contexts,
                // and only waited for once the context is out of the way.
                let resolving = ctx.active_vertex::<Vertex>().cloned().map(&mut resolver);
                let absent = resolving.is_none().then(&absent);
                async move {
                    let outcome = match resolving {
                        Some(resolving) => resolving.await,
                        None => absent.expect("no vertex, so there is an outcome for none"),
                    };
                    (ctx, outcome)
                }
            })
            .buffered(concurrency.get()),
    )
}

/// Helper for implementing [`AsyncAdapter::resolve_property`] and equivalents.
///
/// Like [`helpers::resolve_property_with`](super::helpers::resolve_property_with),
/// for a resolver function that returns a future, `concurrency` of which run at once.
///
/// [`AsyncAdapter::resolve_property`]: super::AsyncAdapter::resolve_property
pub fn resolve_property_with<'vertex, Vertex, V, Fut>(
    contexts: ContextStream<'vertex, V>,
    concurrency: NonZeroUsize,
    resolver: impl FnMut(Vertex) -> Fut + 'vertex,
) -> ContextOutcomeStream<'vertex, V, FieldValue>
where
    Vertex: Debug + Clone + 'vertex,
    V: AsVertex<Vertex> + 'vertex,
    Fut: Future<Output = FieldValue> + 'vertex,
{
    resolve_with(contexts, concurrency, || FieldValue::Null, resolver)
}

/// Helper for implementing [`FallibleAsyncAdapter::resolve_property`].
///
/// Like [`resolve_property_with`], for a resolver function that can fail.
///
/// [`FallibleAsyncAdapter::resolve_property`]: super::FallibleAsyncAdapter::resolve_property
pub fn try_resolve_property_with<'vertex, Vertex, V, E, Fut>(
    contexts: ContextStream<'vertex, V>,
    concurrency: NonZeroUsize,
    resolver: impl FnMut(Vertex) -> Fut + 'vertex,
) -> ContextOutcomeStream<'vertex, V, Result<FieldValue, E>>
where
    Vertex: Debug + Clone + 'vertex,
    V: AsVertex<Vertex> + 'vertex,
    E: 'vertex,
    Fut: Future<Output = Result<FieldValue, E>> + 'vertex,
{
    resolve_with(contexts, concurrency, || Ok(FieldValue::Null), resolver)
}

/// Helper for implementing [`AsyncAdapter::resolve_neighbors`] and equivalents.
///
/// Like [`helpers::resolve_neighbors_with`](super::helpers::resolve_neighbors_with),
/// for a resolver function that returns a future, `concurrency` of which run at once.
/// Each future looks up all the neighbors of one vertex.
///
/// [`AsyncAdapter::resolve_neighbors`]: super::AsyncAdapter::resolve_neighbors
pub fn resolve_neighbors_with<'vertex, Vertex, V, Neighbors, Fut>(
    contexts: ContextStream<'vertex, V>,
    concurrency: NonZeroUsize,
    mut resolver: impl FnMut(Vertex) -> Fut + 'vertex,
) -> ContextOutcomeStream<'vertex, V, VertexStream<'vertex, Vertex>>
where
    Vertex: Debug + Clone + 'vertex,
    V: AsVertex<Vertex> + 'vertex,
    Neighbors: IntoIterator<Item = Vertex, IntoIter: 'vertex>,
    Fut: Future<Output = Neighbors> + 'vertex,
{
    let absent = || -> VertexStream<'vertex, Vertex> { Box::pin(stream::empty()) };
    resolve_with(contexts, concurrency, absent, move |vertex| {
        let neighbors = resolver(vertex);
        async move {
            let neighbors: VertexStream<'vertex, Vertex> = Box::pin(stream::iter(neighbors.await));
            neighbors
        }
    })
}

/// Helper for implementing [`FallibleAsyncAdapter::resolve_neighbors`].
///
/// Like [`resolve_neighbors_with`], for a resolver function that can fail.
/// A lookup that fails becomes the one neighbor of its vertex, which is the error.
///
/// [`FallibleAsyncAdapter::resolve_neighbors`]: super::FallibleAsyncAdapter::resolve_neighbors
pub fn try_resolve_neighbors_with<'vertex, Vertex, V, E, Neighbors, Fut>(
    contexts: ContextStream<'vertex, V>,
    concurrency: NonZeroUsize,
    mut resolver: impl FnMut(Vertex) -> Fut + 'vertex,
) -> ContextOutcomeStream<'vertex, V, VertexStream<'vertex, Result<Vertex, E>>>
where
    Vertex: Debug + Clone + 'vertex,
    V: AsVertex<Vertex> + 'vertex,
    E: 'vertex,
    Neighbors: IntoIterator<Item = Vertex, IntoIter: 'vertex>,
    Fut: Future<Output = Result<Neighbors, E>> + 'vertex,
{
    let absent = || -> VertexStream<'vertex, Result<Vertex, E>> { Box::pin(stream::empty()) };
    resolve_with(contexts, concurrency, absent, move |vertex| {
        let neighbors = resolver(vertex);
        async move {
            let neighbors: VertexStream<'vertex, Result<Vertex, E>> = match neighbors.await {
                Ok(neighbors) => Box::pin(stream::iter(neighbors.into_iter().map(Ok))),
                Err(error) => Box::pin(stream::iter([Err(error)])),
            };
            neighbors
        }
    })
}

/// Helper for implementing [`AsyncAdapter::resolve_coercion`] and equivalents.
///
/// Like [`helpers::resolve_coercion_with`](super::helpers::resolve_coercion_with),
/// for a resolver function that returns a future, `concurrency` of which run at once.
///
/// [`AsyncAdapter::resolve_coercion`]: super::AsyncAdapter::resolve_coercion
pub fn resolve_coercion_with<'vertex, Vertex, V, Fut>(
    contexts: ContextStream<'vertex, V>,
    concurrency: NonZeroUsize,
    resolver: impl FnMut(Vertex) -> Fut + 'vertex,
) -> ContextOutcomeStream<'vertex, V, bool>
where
    Vertex: Debug + Clone + 'vertex,
    V: AsVertex<Vertex> + 'vertex,
    Fut: Future<Output = bool> + 'vertex,
{
    resolve_with(contexts, concurrency, || false, resolver)
}

/// Helper for implementing [`FallibleAsyncAdapter::resolve_coercion`].
///
/// Like [`resolve_coercion_with`], for a resolver function that can fail.
///
/// [`FallibleAsyncAdapter::resolve_coercion`]: super::FallibleAsyncAdapter::resolve_coercion
pub fn try_resolve_coercion_with<'vertex, Vertex, V, E, Fut>(
    contexts: ContextStream<'vertex, V>,
    concurrency: NonZeroUsize,
    resolver: impl FnMut(Vertex) -> Fut + 'vertex,
) -> ContextOutcomeStream<'vertex, V, Result<bool, E>>
where
    Vertex: Debug + Clone + 'vertex,
    V: AsVertex<Vertex> + 'vertex,
    E: 'vertex,
    Fut: Future<Output = Result<bool, E>> + 'vertex,
{
    resolve_with(contexts, concurrency, || Ok(false), resolver)
}
