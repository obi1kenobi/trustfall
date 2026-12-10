//! Executes a [`FallibleAdapter`]: one whose resolvers can report that they failed.

use std::{iter, marker::PhantomData, ops::Deref, sync::Arc};

use itertools::Either;

use crate::ir::{EdgeParameters, FieldValue};

use super::{
    AsVertex, FallibleAdapter, ResolveEdgeInfo, ResolveInfo,
    bypass::{bypass, coercion_rows, expand, property_row},
    erasure::{ContextOutcomes, Contexts, Erased, ErasedAdapter, Erasure, Expansion, Neighbors},
};

type Rows<'a, T, E> = Box<dyn Iterator<Item = Result<T, E>> + 'a>;

/// Erases every stage to a boxed iterator of rows, each of which may have failed with an `E`.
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
        Box::new(expand(stage, f))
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
        let outcomes = bypass(contexts.0, |contexts| {
            self.0.resolve_property(Box::new(contexts), type_name, property_name, resolve_info)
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
                Box::new(contexts),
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
            self.0.resolve_coercion(Box::new(contexts), type_name, coerce_to_type, resolve_info)
        });
        rows(outcomes.flat_map(coercion_rows))
    }
}
