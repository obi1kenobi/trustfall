use std::{fmt::Debug, sync::Arc};

use futures_util::StreamExt;

use crate::ir::{EdgeParameters, FieldValue};

use super::{
    AsVertex, AsyncAdapter, ContextOutcomeStream, ContextStream, ResolveEdgeInfo, ResolveInfo,
    Typename, VertexStream,
};

/// A simplified variant of the [`AsyncAdapter`] trait.
///
/// This is to [`AsyncAdapter`] what [`BasicAdapter`](super::basic_adapter::BasicAdapter)
/// is to [`Adapter`](super::Adapter): implementing it provides an [`AsyncAdapter`] implementation,
/// in exchange for names that are `&str`, no query information to optimize with,
/// and a `__typename` property that is resolved from the vertex's [`Typename`].
///
/// Each method otherwise has the contract of the [`AsyncAdapter`] method with the same name.
pub trait AsyncBasicAdapter<'vertex> {
    /// The type of vertices in the dataset this adapter queries.
    /// See [`BasicAdapter::Vertex`](super::basic_adapter::BasicAdapter::Vertex).
    type Vertex: Typename + Clone + Debug + 'vertex;

    /// Like [`AsyncAdapter::resolve_starting_vertices`].
    fn resolve_starting_vertices(
        &self,
        edge_name: &str,
        parameters: &EdgeParameters,
    ) -> VertexStream<'vertex, Self::Vertex>;

    /// Like [`AsyncAdapter::resolve_property`]. This is never called for `__typename`.
    fn resolve_property<V: AsVertex<Self::Vertex> + 'vertex>(
        &self,
        contexts: ContextStream<'vertex, V>,
        type_name: &str,
        property_name: &str,
    ) -> ContextOutcomeStream<'vertex, V, FieldValue>;

    /// Like [`AsyncAdapter::resolve_neighbors`].
    fn resolve_neighbors<V: AsVertex<Self::Vertex> + 'vertex>(
        &self,
        contexts: ContextStream<'vertex, V>,
        type_name: &str,
        edge_name: &str,
        parameters: &EdgeParameters,
    ) -> ContextOutcomeStream<'vertex, V, VertexStream<'vertex, Self::Vertex>>;

    /// Like [`AsyncAdapter::resolve_coercion`].
    fn resolve_coercion<V: AsVertex<Self::Vertex> + 'vertex>(
        &self,
        contexts: ContextStream<'vertex, V>,
        type_name: &str,
        coerce_to_type: &str,
    ) -> ContextOutcomeStream<'vertex, V, bool>;

    /// Resolve the `__typename` special property, which is the name of the vertex's type.
    ///
    /// The default implementation uses the [`Typename`] trait implemented by `Self::Vertex`.
    fn resolve_typename<V: AsVertex<Self::Vertex> + 'vertex>(
        &self,
        contexts: ContextStream<'vertex, V>,
        _type_name: &str,
    ) -> ContextOutcomeStream<'vertex, V, FieldValue> {
        Box::pin(contexts.map(|ctx| {
            let typename = ctx
                .active_vertex::<Self::Vertex>()
                .map_or(FieldValue::Null, |vertex| vertex.typename().into());
            (ctx, typename)
        }))
    }
}

impl<'vertex, T: AsyncBasicAdapter<'vertex>> AsyncAdapter<'vertex> for T {
    type Vertex = T::Vertex;

    fn resolve_starting_vertices(
        &self,
        edge_name: &Arc<str>,
        parameters: &EdgeParameters,
        _resolve_info: &ResolveInfo,
    ) -> VertexStream<'vertex, Self::Vertex> {
        AsyncBasicAdapter::resolve_starting_vertices(self, edge_name, parameters)
    }

    fn resolve_property<V: AsVertex<Self::Vertex> + 'vertex>(
        &self,
        contexts: ContextStream<'vertex, V>,
        type_name: &Arc<str>,
        property_name: &Arc<str>,
        _resolve_info: &ResolveInfo,
    ) -> ContextOutcomeStream<'vertex, V, FieldValue> {
        if property_name.as_ref() == "__typename" {
            return self.resolve_typename(contexts, type_name);
        }

        AsyncBasicAdapter::resolve_property(self, contexts, type_name, property_name)
    }

    fn resolve_neighbors<V: AsVertex<Self::Vertex> + 'vertex>(
        &self,
        contexts: ContextStream<'vertex, V>,
        type_name: &Arc<str>,
        edge_name: &Arc<str>,
        parameters: &EdgeParameters,
        _resolve_info: &ResolveEdgeInfo,
    ) -> ContextOutcomeStream<'vertex, V, VertexStream<'vertex, Self::Vertex>> {
        AsyncBasicAdapter::resolve_neighbors(self, contexts, type_name, edge_name, parameters)
    }

    fn resolve_coercion<V: AsVertex<Self::Vertex> + 'vertex>(
        &self,
        contexts: ContextStream<'vertex, V>,
        type_name: &Arc<str>,
        coerce_to_type: &Arc<str>,
        _resolve_info: &ResolveInfo,
    ) -> ContextOutcomeStream<'vertex, V, bool> {
        AsyncBasicAdapter::resolve_coercion(self, contexts, type_name, coerce_to_type)
    }
}
