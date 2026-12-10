//! The types of the pipeline that a query is executed as.
//!
//! A query becomes a pipeline of iterator adaptors, one stage built on top of another.
//! The concrete type of that pipeline depends on the query, so each stage is converted
//! to a single type before the next one is built: its type is erased.
//!
//! The interpreter is generic over which type that is, and over the combinators that build one
//! stage from another. That choice is an [`Erasure`], and it is made by the kind of adapter
//! being queried, which is what lets the interpreter itself be written only once.

use std::{fmt::Debug, sync::Arc};

use crate::ir::{EdgeParameters, FieldValue};

use super::{
    Adapter, AsVertex, ContextIterator, ContextOutcomeIterator, DataContext, ResolveEdgeInfo,
    ResolveInfo, VertexIterator,
};

/// A choice of the type that stands in for every stage of a query's pipeline.
pub(super) trait Erasure: 'static {
    type Stage<'a, T: 'a>: Iterator<Item = T> + 'a;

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
}

/// A stage of a query's pipeline, with its type erased by `E`.
///
/// Rust cannot infer `E` from the associated type `E::Stage<'a, T>`, but it can from this type.
/// Without it, every call passing a stage to a function generic over `E` would have to name `E`.
pub(super) struct Erased<'a, E: Erasure, T: 'a>(pub(super) E::Stage<'a, T>);

/// These combinators take precedence over the [`Iterator`] ones with the same names.
/// Each returns a stage that is already erased, ready for the next one to be built on it.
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
}

impl<'a, E: Erasure, T: 'a> Iterator for Erased<'a, E, T> {
    type Item = T;

    fn next(&mut self) -> Option<T> {
        self.0.next()
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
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
