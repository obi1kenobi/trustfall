//! The types of the pipeline that a query is executed as.
//!
//! A query becomes a pipeline of iterator adaptors or stream combinators, one stage built on
//! top of another. The concrete type of that pipeline depends on the query, so each stage is
//! converted to a single type before the next one is built: its type is erased.
//!
//! The interpreter is generic over which type that is, and over the combinators that build one
//! stage from another. That choice is an [`Erasure`], and it is made by the kind of adapter
//! being queried, which is what lets the interpreter itself be written only once.
//!
//! # Rows that fail
//!
//! A stage produces rows, and a row may have failed: producing it required something
//! of the adapter that the adapter could not provide. The combinators only ever show
//! the interpreter the rows that have not failed, and carry the failed ones along in their place
//! in the order. Query logic is therefore written as though nothing could fail, except where
//! a failure means more than that, as when a failed element fails a whole `@fold`.
//!
//! # Reading stages
//!
//! The interpreter does not read a stage itself. It asks the erasure to, through combinators
//! such as [`Erasure::expand`] and [`Erasure::try_collect`], which are also where a failure
//! that means more is dealt with. Each erasure reads its stages as their type requires:
//! the one for [`Adapter`] reads its iterators just as an interpreter for `Adapter` alone would.

use std::{convert::Infallible, fmt::Debug, sync::Arc};

use crate::ir::{EdgeParameters, FieldValue};

use super::{
    Adapter, AsVertex, ContextIterator, ContextOutcomeIterator, DataContext, ResolveEdgeInfo,
    ResolveInfo, VertexIterator,
};

/// A choice of the type that stands in for every stage of a query's pipeline.
pub(super) trait Erasure: 'static {
    /// Why a row failed. An erasure whose rows cannot fail uses [`Infallible`].
    type Error;

    type Stage<'a, T: 'a>: 'a;

    fn erase<'a, T: 'a>(iterator: impl Iterator<Item = T> + 'a) -> Self::Stage<'a, T>;

    fn map<'a, T: 'a, U: 'a>(
        stage: Self::Stage<'a, T>,
        f: impl FnMut(T) -> U + 'a,
    ) -> Self::Stage<'a, U>;

    fn filter_map<'a, T: 'a, U: 'a>(
        stage: Self::Stage<'a, T>,
        f: impl FnMut(T) -> Option<U> + 'a,
    ) -> Self::Stage<'a, U>;

    fn flat_map<'a, T: 'a, I: IntoIterator<IntoIter: 'a> + 'a>(
        stage: Self::Stage<'a, T>,
        f: impl FnMut(T) -> I + 'a,
    ) -> Self::Stage<'a, I::Item>;

    /// Each row comes with a stage of its neighbors. `f` makes an [`Expansion`] of the row,
    /// which turns each neighbor into a row.
    fn expand<'a, T: 'a, X: Expansion<Neighbor: 'a, Row: 'a> + 'a>(
        stage: Self::Stage<'a, (T, Self::Stage<'a, X::Neighbor>)>,
        f: impl FnMut(T) -> X + 'a,
    ) -> Self::Stage<'a, X::Row>;

    /// A value that may only be known once stages have been read further. Where stages never
    /// suspend, it is the value itself: reading them is no more than a loop, and nothing waits.
    type Later<'a, T: 'a>: 'a;

    fn ready<'a, T: 'a>(value: T) -> Self::Later<'a, T>;

    /// The value that `f` makes of `later`'s, once that is known.
    fn then<'a, T: 'a, U: 'a>(
        later: Self::Later<'a, T>,
        f: impl FnOnce(T) -> U + 'a,
    ) -> Self::Later<'a, U>;

    /// Like `map`, for an `f` that can also fail the row, and that may have to read
    /// other stages in order to do so.
    fn try_map<'a, T: 'a, U: 'a>(
        stage: Self::Stage<'a, T>,
        f: impl FnMut(T) -> Self::Later<'a, Result<U, Self::Error>> + 'a,
    ) -> Self::Stage<'a, U>;

    /// Like `filter_map`, for an `f` that can also fail the row, and that may have to read
    /// other stages in order to decide.
    fn try_filter_map<'a, T: 'a, U: 'a>(
        stage: Self::Stage<'a, T>,
        f: impl FnMut(T) -> Self::Later<'a, Result<Option<U>, Self::Error>> + 'a,
    ) -> Self::Stage<'a, U>;

    /// Collects up to `limit` rows, stopping at the first that failed.
    fn try_collect<'a, T: 'a>(
        stage: Self::Stage<'a, T>,
        limit: usize,
    ) -> Self::Later<'a, Result<Vec<T>, Self::Error>>;

    /// Adds every row of the stage to `rows` with `add`, stopping at the first that failed.
    fn try_fold<'a, T: 'a, A: 'a>(
        stage: Self::Stage<'a, T>,
        rows: A,
        add: impl FnMut(&mut A, T) + 'a,
    ) -> Self::Later<'a, Result<A, Self::Error>>;
}

/// How a row becomes rows, one for each of its neighbors and perhaps one more at the end.
///
/// It is given each neighbor in turn rather than the stage of them,
/// so that the erasure can read that stage as its type requires.
pub(super) trait Expansion {
    type Neighbor;
    type Row;

    /// The row of the next neighbor.
    fn neighbor(&mut self, neighbor: Self::Neighbor) -> Self::Row;

    /// Takes the place of [`Expansion::neighbor`] for a neighbor that failed, whose failure
    /// is a row of its own. Returns a row to produce ahead of that one, if there is one.
    fn failed_neighbor(&mut self) -> Option<Self::Row>;

    /// The row to produce once there are no more neighbors, if there is one.
    fn end(&mut self) -> Option<Self::Row>;
}

/// A value that may only be known once stages have been read further, as `E` represents it.
///
/// Like [`Erased`], this lets Rust infer `E`.
pub(super) struct Eventually<'a, E: Erasure, T: 'a>(pub(super) E::Later<'a, T>);

impl<'a, E: Erasure, T: 'a> Eventually<'a, E, T> {
    pub(super) fn ready(value: T) -> Self {
        Self(E::ready(value))
    }

    pub(super) fn then<U: 'a>(self, f: impl FnOnce(T) -> U + 'a) -> Eventually<'a, E, U> {
        Eventually(E::then(self.0, f))
    }
}

/// A stage of a query's pipeline, with its type erased by `E`.
///
/// Rust cannot infer `E` from the associated type `E::Stage<'a, T>`, but it can from this type.
/// Without it, every call passing a stage to a function generic over `E` would have to name `E`.
pub(super) struct Erased<'a, E: Erasure, T: 'a>(pub(super) E::Stage<'a, T>);

/// The combinators of `E`, each returning a stage that is already erased,
/// ready for the next one to be built on it. Their functions see only the rows
/// that have not failed.
impl<'a, E: Erasure, T: 'a> Erased<'a, E, T> {
    pub(super) fn new(iterator: impl Iterator<Item = T> + 'a) -> Self {
        Self(E::erase(iterator))
    }

    pub(super) fn map<U: 'a>(self, f: impl FnMut(T) -> U + 'a) -> Erased<'a, E, U> {
        Erased(E::map(self.0, f))
    }

    pub(super) fn filter_map<U: 'a>(self, f: impl FnMut(T) -> Option<U> + 'a) -> Erased<'a, E, U> {
        Erased(E::filter_map(self.0, f))
    }

    pub(super) fn flat_map<I: IntoIterator<IntoIter: 'a> + 'a>(
        self,
        f: impl FnMut(T) -> I + 'a,
    ) -> Erased<'a, E, I::Item> {
        Erased(E::flat_map(self.0, f))
    }

    pub(super) fn try_map<U: 'a>(
        self,
        mut f: impl FnMut(T) -> Eventually<'a, E, Result<U, E::Error>> + 'a,
    ) -> Erased<'a, E, U> {
        Erased(E::try_map(self.0, move |row| f(row).0))
    }

    pub(super) fn try_filter_map<U: 'a>(
        self,
        mut f: impl FnMut(T) -> Eventually<'a, E, Result<Option<U>, E::Error>> + 'a,
    ) -> Erased<'a, E, U> {
        Erased(E::try_filter_map(self.0, move |row| f(row).0))
    }

    /// Collects up to `limit` rows, stopping at the first that failed.
    pub(super) fn try_collect(self, limit: usize) -> Eventually<'a, E, Result<Vec<T>, E::Error>> {
        Eventually(E::try_collect(self.0, limit))
    }

    /// Adds every row to `rows` with `add`, stopping at the first that failed.
    pub(super) fn try_fold<A: 'a>(
        self,
        rows: A,
        add: impl FnMut(&mut A, T) + 'a,
    ) -> Eventually<'a, E, Result<A, E::Error>> {
        Eventually(E::try_fold(self.0, rows, add))
    }
}

/// A stage whose rows come with stages of their neighbors.
impl<'a, E: Erasure, T: 'a, Neighbors: 'a> Erased<'a, E, (T, Neighbors)> {
    pub(super) fn expand<X: Expansion<Neighbor: 'a, Row: 'a> + 'a>(
        self,
        f: impl FnMut(T) -> X + 'a,
    ) -> Erased<'a, E, X::Row>
    where
        E: Erasure<Stage<'a, X::Neighbor> = Neighbors>,
    {
        Erased(E::expand(self.0, f))
    }
}

/// An adapter as the interpreter executes it: one whose resolvers consume and produce stages.
///
/// Each kind of adapter is executed by implementing this trait for it. The resolver methods
/// have the contracts of the [`Adapter`] methods with the same names.
pub(super) trait ErasedAdapter<'vertex> {
    type Vertex: Clone + Debug + 'vertex;

    type Erasure: Erasure;

    fn resolve_starting_vertices(
        &self,
        edge_name: &Arc<str>,
        parameters: &EdgeParameters,
        resolve_info: &ResolveInfo,
    ) -> Erased<'vertex, Self::Erasure, Self::Vertex>;

    fn resolve_property<V: AsVertex<Self::Vertex> + 'vertex>(
        &self,
        contexts: Contexts<'vertex, Self, V>,
        type_name: &Arc<str>,
        property_name: &Arc<str>,
        resolve_info: &ResolveInfo,
    ) -> ContextOutcomes<'vertex, Self, FieldValue, V>;

    fn resolve_neighbors<V: AsVertex<Self::Vertex> + 'vertex>(
        &self,
        contexts: Contexts<'vertex, Self, V>,
        type_name: &Arc<str>,
        edge_name: &Arc<str>,
        parameters: &EdgeParameters,
        resolve_info: &ResolveEdgeInfo,
    ) -> ContextOutcomes<'vertex, Self, Neighbors<'vertex, Self>, V>;

    fn resolve_coercion<V: AsVertex<Self::Vertex> + 'vertex>(
        &self,
        contexts: Contexts<'vertex, Self, V>,
        type_name: &Arc<str>,
        coerce_to_type: &Arc<str>,
        resolve_info: &ResolveInfo,
    ) -> ContextOutcomes<'vertex, Self, bool, V>;
}

/// The [`ContextIterator`] of the [`ErasedAdapter`] `A`.
pub(super) type Contexts<'vertex, A, V = <A as ErasedAdapter<'vertex>>::Vertex> =
    Erased<'vertex, <A as ErasedAdapter<'vertex>>::Erasure, DataContext<V>>;

/// The [`ContextOutcomeIterator`] of the [`ErasedAdapter`] `A`.
pub(super) type ContextOutcomes<'vertex, A, O, V = <A as ErasedAdapter<'vertex>>::Vertex> =
    Erased<'vertex, <A as ErasedAdapter<'vertex>>::Erasure, (DataContext<V>, O)>;

/// The neighbors that the [`ErasedAdapter`] `A` resolves for one context.
/// Each of them is a row of its own, and so may fail by itself.
///
/// This is the stage type itself, rather than [`Erased`], so that it is the same type as
/// the one the adapter produced: the outcomes holding it then need no conversion.
pub(super) type Neighbors<'vertex, A> = <<A as ErasedAdapter<'vertex>>::Erasure as Erasure>::Stage<
    'vertex,
    <A as ErasedAdapter<'vertex>>::Vertex,
>;

/// Erases every stage to the boxed iterator that an [`Adapter`] consumes and produces.
///
/// Stages then cross to and from the adapter as they are, and the combinators are
/// those of [`Iterator`]: this is the pipeline an interpreter for [`Adapter`] alone would build.
pub(super) struct BoxedIterators;

impl Erasure for BoxedIterators {
    type Error = Infallible;

    type Stage<'a, T: 'a> = Box<dyn Iterator<Item = T> + 'a>;

    fn erase<'a, T: 'a>(iterator: impl Iterator<Item = T> + 'a) -> Self::Stage<'a, T> {
        Box::new(iterator)
    }

    fn map<'a, T: 'a, U: 'a>(
        stage: Self::Stage<'a, T>,
        f: impl FnMut(T) -> U + 'a,
    ) -> Self::Stage<'a, U> {
        Box::new(stage.map(f))
    }

    fn filter_map<'a, T: 'a, U: 'a>(
        stage: Self::Stage<'a, T>,
        f: impl FnMut(T) -> Option<U> + 'a,
    ) -> Self::Stage<'a, U> {
        Box::new(stage.filter_map(f))
    }

    fn flat_map<'a, T: 'a, I: IntoIterator<IntoIter: 'a> + 'a>(
        stage: Self::Stage<'a, T>,
        f: impl FnMut(T) -> I + 'a,
    ) -> Self::Stage<'a, I::Item> {
        Box::new(stage.flat_map(f))
    }

    fn expand<'a, T: 'a, X: Expansion<Neighbor: 'a, Row: 'a> + 'a>(
        stage: Self::Stage<'a, (T, Self::Stage<'a, X::Neighbor>)>,
        f: impl FnMut(T) -> X + 'a,
    ) -> Self::Stage<'a, X::Row> {
        Box::new(Expanded { rows: stage, f, current: None })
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
        mut f: impl FnMut(T) -> Result<U, Infallible> + 'a,
    ) -> Self::Stage<'a, U> {
        Box::new(stage.map(move |row| {
            let Ok(row) = f(row);
            row
        }))
    }

    fn try_filter_map<'a, T: 'a, U: 'a>(
        stage: Self::Stage<'a, T>,
        mut f: impl FnMut(T) -> Result<Option<U>, Infallible> + 'a,
    ) -> Self::Stage<'a, U> {
        Box::new(stage.filter_map(move |row| {
            let Ok(row) = f(row);
            row
        }))
    }

    fn try_collect<'a, T: 'a>(
        stage: Self::Stage<'a, T>,
        limit: usize,
    ) -> Result<Vec<T>, Infallible> {
        Ok(stage.take(limit).collect())
    }

    fn try_fold<'a, T: 'a, A: 'a>(
        stage: Self::Stage<'a, T>,
        mut rows: A,
        mut add: impl FnMut(&mut A, T) + 'a,
    ) -> Result<A, Infallible> {
        for row in stage {
            add(&mut rows, row);
        }
        Ok(rows)
    }
}

/// The rows of [`BoxedIterators::expand`].
struct Expanded<'a, Rows, F, X: Expansion> {
    rows: Rows,
    f: F,
    /// The expansion of the row being expanded, with the neighbors it has yet to be given.
    current: Option<(X, VertexIterator<'a, X::Neighbor>)>,
}

impl<'a, T, X, Rows, F> Iterator for Expanded<'a, Rows, F, X>
where
    X: Expansion,
    Rows: Iterator<Item = (T, VertexIterator<'a, X::Neighbor>)>,
    F: FnMut(T) -> X,
{
    type Item = X::Row;

    fn next(&mut self) -> Option<X::Row> {
        loop {
            if let Some((expansion, neighbors)) = &mut self.current {
                if let Some(neighbor) = neighbors.next() {
                    return Some(expansion.neighbor(neighbor));
                }
                let row = expansion.end();
                self.current = None;
                if row.is_some() {
                    return row;
                }
            }
            let (row, neighbors) = self.rows.next()?;
            self.current = Some(((self.f)(row), neighbors));
        }
    }
}

impl<'a, T: 'a> From<Box<dyn Iterator<Item = T> + 'a>> for Erased<'a, BoxedIterators, T> {
    fn from(iterator: Box<dyn Iterator<Item = T> + 'a>) -> Self {
        Self(iterator)
    }
}

impl<'a, T: 'a> From<Erased<'a, BoxedIterators, T>> for Box<dyn Iterator<Item = T> + 'a> {
    fn from(stage: Erased<'a, BoxedIterators, T>) -> Self {
        stage.0
    }
}

impl<'vertex, A: Adapter<'vertex>> ErasedAdapter<'vertex> for A {
    type Vertex = A::Vertex;

    type Erasure = BoxedIterators;

    fn resolve_starting_vertices(
        &self,
        edge_name: &Arc<str>,
        parameters: &EdgeParameters,
        resolve_info: &ResolveInfo,
    ) -> Erased<'vertex, Self::Erasure, Self::Vertex> {
        Adapter::resolve_starting_vertices(self, edge_name, parameters, resolve_info).into()
    }

    fn resolve_property<V: AsVertex<Self::Vertex> + 'vertex>(
        &self,
        contexts: Contexts<'vertex, Self, V>,
        type_name: &Arc<str>,
        property_name: &Arc<str>,
        resolve_info: &ResolveInfo,
    ) -> ContextOutcomes<'vertex, Self, FieldValue, V> {
        let contexts: ContextIterator<'vertex, V> = contexts.into();
        Adapter::resolve_property(self, contexts, type_name, property_name, resolve_info).into()
    }

    fn resolve_neighbors<V: AsVertex<Self::Vertex> + 'vertex>(
        &self,
        contexts: Contexts<'vertex, Self, V>,
        type_name: &Arc<str>,
        edge_name: &Arc<str>,
        parameters: &EdgeParameters,
        resolve_info: &ResolveEdgeInfo,
    ) -> ContextOutcomes<'vertex, Self, Neighbors<'vertex, Self>, V> {
        let contexts: ContextIterator<'vertex, V> = contexts.into();
        let outcomes: ContextOutcomeIterator<'vertex, V, VertexIterator<'vertex, Self::Vertex>> =
            Adapter::resolve_neighbors(
                self,
                contexts,
                type_name,
                edge_name,
                parameters,
                resolve_info,
            );
        outcomes.into()
    }

    fn resolve_coercion<V: AsVertex<Self::Vertex> + 'vertex>(
        &self,
        contexts: Contexts<'vertex, Self, V>,
        type_name: &Arc<str>,
        coerce_to_type: &Arc<str>,
        resolve_info: &ResolveInfo,
    ) -> ContextOutcomes<'vertex, Self, bool, V> {
        let contexts: ContextIterator<'vertex, V> = contexts.into();
        Adapter::resolve_coercion(self, contexts, type_name, coerce_to_type, resolve_info).into()
    }
}
