use std::{cell::LazyCell, collections::BTreeMap, fmt::Debug, sync::Arc};

use itertools::{EitherOrBoth, Itertools};

use crate::{
    ir::{
        Argument, ContextField, Eid, FieldRef, FieldValue, FoldSpecificFieldKind, IREdge, IRFold,
        IRQueryComponent, IRVertex, IndexedQuery, LocalField, Operation, Recursive, Vid,
    },
    util::BTreeMapTryInsertExt,
};

use super::{
    Adapter, AsVertex, ContextIterator, ContextOutcomeIterator, DataContext, InterpretedQuery,
    ResolveEdgeInfo, ResolveInfo, TaggedValue, ValueOrVec, VertexIterator,
    error::QueryArgumentsError, filtering::apply_filter,
};

#[derive(Debug, Clone)]
pub(super) struct QueryCarrier {
    pub(in crate::interpreter) query: Option<InterpretedQuery>,
}

/// Executes an [`IndexedQuery`]. Callers must ensure that each [`IRQueryComponent`]
/// satisfies its traversal and ID requirements, even if indexing succeeded.
#[allow(clippy::type_complexity)]
pub fn interpret_ir<'query, AdapterT: Adapter<'query> + 'query>(
    adapter: Arc<AdapterT>,
    indexed_query: Arc<IndexedQuery>,
    arguments: Arc<BTreeMap<Arc<str>, FieldValue>>,
) -> Result<Box<dyn Iterator<Item = BTreeMap<Arc<str>, FieldValue>> + 'query>, QueryArgumentsError>
{
    let query = InterpretedQuery::from_query_and_arguments(indexed_query, arguments)?;
    let root_vid = query.indexed_query.ir_query.root_component.root;

    let ir_query = &query.indexed_query.ir_query;
    let root_edge = &ir_query.root_name;
    let root_edge_parameters = &ir_query.root_parameters;

    let mut carrier = QueryCarrier { query: None };

    let resolve_info = ResolveInfo::new(query.clone(), root_vid, false);

    let iterator = Box::new(
        adapter
            .resolve_starting_vertices(root_edge, root_edge_parameters, &resolve_info)
            .map(|x| DataContext::new(Some(x))),
    );
    carrier.query = Some(resolve_info.into_inner());

    let component = &ir_query.root_component;
    let (iterator, active_vid) =
        compute_component(&adapter, &mut carrier, component, iterator, false);
    let (iterator, _) =
        resolve_output_properties(adapter.as_ref(), &mut carrier, component, active_vid, iterator);
    Ok(construct_outputs(&query, iterator))
}

fn coerce_if_needed<'query, AdapterT: Adapter<'query>>(
    adapter: &AdapterT,
    carrier: &mut QueryCarrier,
    vertex: &IRVertex,
    iterator: ContextIterator<'query, AdapterT::Vertex>,
) -> ContextIterator<'query, AdapterT::Vertex> {
    let Some(coerced_from) = &vertex.coerced_from_type else {
        return iterator;
    };

    let query = carrier.query.take().expect("query was not returned");
    let resolve_info = ResolveInfo::new(query, vertex.vid, false);
    let coercion_iter =
        adapter.resolve_coercion(iterator, coerced_from, &vertex.type_name, &resolve_info);
    carrier.query = Some(resolve_info.into_inner());

    Box::new(coercion_iter.filter_map(|(ctx, can_coerce)| {
        // When an `@optional` edge has no neighbors, there's no vertex to coerce
        // even several edges into the block. The adapter must report `false`,
        // but `@optional` requires us to keep the row with `null` outputs
        // for that block.
        (can_coerce || ctx.within_nonexistent_optional()).then_some(ctx)
    }))
}

/// All contexts in `iterator` are at `active_vid`, so we can decide once
/// whether the rows need a lookup and clone. A missing `@optional` edge
/// leaves a row at a known `Vid` with no active vertex.
fn activate_if_needed<'query, V: Clone + Debug + 'query>(
    iterator: ContextIterator<'query, V>,
    active_vid: Vid,
    target_vid: Vid,
) -> ContextIterator<'query, V> {
    if active_vid == target_vid {
        iterator
    } else {
        Box::new(iterator.map(move |context| context.activate_vertex(&target_vid)))
    }
}

/// Returns an iterator and the `Vid` active in every context it yields.
/// This `Vid` must equal `final_active_vid(component)`, even when a missing
/// `@optional` leaves a context without a data vertex at that `Vid`.
///
/// If `can_peek` is true, we may call `peek()` while constructing the iterator.
/// This requests the first context that hasn't been filtered out by a prior step,
/// such as a filter on the upper bound on a fold's count.
/// If no contexts remain, we can skip setting up the rest of the component.
///
/// To ensure lazy evaluation, set `can_peek` only if the caller is guaranteed
/// to request at least one context from the returned iterator.
fn compute_component<'query, AdapterT: Adapter<'query> + 'query>(
    adapter: &Arc<AdapterT>,
    carrier: &mut QueryCarrier,
    component: &IRQueryComponent,
    mut iterator: ContextIterator<'query, AdapterT::Vertex>,
    mut can_peek: bool,
) -> (ContextIterator<'query, AdapterT::Vertex>, Vid) {
    let component_root_vid = component.root;
    let root_vertex = &component.vertices[&component_root_vid];
    debug_assert_eq!(root_vertex.vid, component_root_vid);

    iterator =
        perform_entry_into_new_vertex(adapter.as_ref(), carrier, component, root_vertex, iterator);

    if component.edges.is_empty() && component.folds.is_empty() {
        return (iterator, component_root_vid);
    }

    let mut active_vid = component_root_vid;
    #[cfg(debug_assertions)]
    let mut visited_vids = btreeset! {component_root_vid};

    let steps = component
        .edges
        .values()
        .merge_join_by(component.folds.values(), |edge, fold| edge.eid.cmp(&fold.eid));
    for step in steps {
        match step {
            EitherOrBoth::Left(edge) => {
                #[cfg(debug_assertions)]
                {
                    assert!(visited_vids.contains(&edge.from_vid));
                    assert!(visited_vids.insert(edge.to_vid));
                }

                iterator =
                    expand_edge(adapter.as_ref(), carrier, component, edge, active_vid, iterator);
                active_vid = edge.to_vid;
            }
            EitherOrBoth::Right(fold) => {
                #[cfg(debug_assertions)]
                {
                    assert!(visited_vids.contains(&fold.from_vid));
                    assert!(visited_vids.insert(fold.to_vid));
                }

                let Some(next_iterator) = compute_fold(
                    adapter,
                    carrier,
                    component,
                    fold,
                    active_vid,
                    iterator,
                    &mut can_peek,
                ) else {
                    // No later traversal can produce a context without an input.
                    // Even for an empty iterator, we must return the `Vid`
                    // that a full traversal would leave active.
                    return (Box::new(std::iter::empty()), final_active_vid(component));
                };
                iterator = next_iterator;
                // A fold visits its destination in a separate component,
                // leaving its source active here.
                active_vid = fold.from_vid;
            }
            EitherOrBoth::Both(edge, _) => unreachable!("edge and fold share {:?}", edge.eid),
        }
    }

    debug_assert_eq!(active_vid, final_active_vid(component));
    (iterator, active_vid)
}

fn final_active_vid(component: &IRQueryComponent) -> Vid {
    // A full traversal by `compute_component()` visits edges and folds in increasing `Eid` order.
    // Its last step leaves the edge's destination or the fold's source active.
    let last_edge = component.edges.last_key_value().map(|(eid, edge)| (eid, edge.to_vid));
    let last_fold = component.folds.last_key_value().map(|(eid, fold)| (eid, fold.from_vid));
    last_edge.max(last_fold).map_or(component.root, |(_, vid)| vid)
}

fn resolve_output_properties<'query, AdapterT: Adapter<'query>>(
    adapter: &AdapterT,
    carrier: &mut QueryCarrier,
    component: &IRQueryComponent,
    mut active_vid: Vid,
    mut output_iterator: ContextIterator<'query, AdapterT::Vertex>,
) -> (ContextIterator<'query, AdapterT::Vertex>, Vid) {
    let mut query = carrier.query.take().expect("query was not returned");

    // `BTreeMap` visits values in key order, so calls to `resolve_property()`
    // follow a deterministic order by output name. At the query root and in folds,
    // we match values to names by position.
    //
    // As a possible future optimization, it may be desirable to group outputs by `Vid`
    // to minimize the number of vertex activations. If so, we'd first have to explicitly compute
    // an order of outputs, since alphanumeric sort key order wouldn't work anymore.
    for context_field in component.outputs.values() {
        // Each output field belongs to this component, so we never need
        // to look it up as an imported tag. If a missing `@optional` edge
        // leaves no data vertex at the field's `Vid`, the adapter returns `null`.
        //
        // By the time we resolve a row's outputs, it has finished traversing
        // this component. We can leave the field's `Vid` active for the next output.
        let vertex_id = context_field.vertex_id;
        let moved_iterator = activate_if_needed(output_iterator, active_vid, vertex_id);
        active_vid = vertex_id;

        let resolve_info = ResolveInfo::new(query, vertex_id, true);

        let type_name = &component.vertices[&vertex_id].type_name;
        let field_data_iterator = adapter.resolve_property(
            moved_iterator,
            type_name,
            &context_field.field_name,
            &resolve_info,
        );
        query = resolve_info.into_inner();

        output_iterator = Box::new(field_data_iterator.map(|(mut context, value)| {
            context.values.push(value);
            context
        }));
    }

    carrier.query = Some(query);
    (output_iterator, active_vid)
}

fn construct_outputs<'query, V: 'query>(
    query: &InterpretedQuery,
    output_iterator: ContextIterator<'query, V>,
) -> Box<dyn Iterator<Item = BTreeMap<Arc<str>, FieldValue>> + 'query> {
    let root_component = query.indexed_query.ir_query.root_component.clone();
    #[cfg(debug_assertions)]
    let expected_output_names: std::collections::BTreeSet<_> =
        query.indexed_query.outputs.keys().cloned().collect();

    // `BTreeMap::from_iter()` buffers and sorts entries even if they're already
    // in key order. Cloning a template avoids repeating that work for every row.
    //
    // `LazyCell` skips template construction for queries with no results and
    // releases its reference to `root_component` as soon as it builds the template.
    let output_template = LazyCell::new(move || {
        root_component
            .outputs
            .keys()
            .map(|name| (name.clone(), FieldValue::Null))
            .collect::<BTreeMap<_, _>>()
    });

    Box::new(output_iterator.map(move |context| {
        let mut output = LazyCell::force(&output_template).clone();
        assert!(
            context.values.len() == output.len(),
            "expected {:?} but got {:?}",
            output.keys(),
            context.values
        );

        // We append one value per entry in `root_component.outputs`, ordered
        // by output name, including aliases. The template has exactly those keys,
        // so `BTreeMap::values_mut()` visits the matching slots in the same order.
        // The length check above rules out silent truncation by `zip()`.
        for (slot, value) in output.values_mut().zip(context.values) {
            *slot = value;
        }

        // Folded outputs can sort between property outputs, so insert them
        // only after matching all property values to their names.
        if let Some(extras) = context.extras {
            for ((_, output_name), output_value) in extras.folded_values {
                let existing = output.insert(output_name, output_value.into());
                assert!(existing.is_none());
            }
        }

        // `expected_output_names` includes the full set of outputs.
        // We ensure our optimizations didn't accidentally skip any output
        // or have one folded output overwrite another.
        #[cfg(debug_assertions)]
        debug_assert_eq!(expected_output_names, output.keys().cloned().collect());

        output
    }))
}

/// Extracts numeric [`FieldValue`] into a `usize`, clamping negative numbers to 0.
/// Returns `None` on `FieldValue::Null`, and panics otherwise.
fn usize_from_field_value(field_value: &FieldValue) -> Option<usize> {
    match field_value {
        FieldValue::Int64(num) => {
            Some(usize::try_from(*num.max(&0)).expect("i64 can be converted to usize"))
        }
        FieldValue::Uint64(num) => {
            Some(usize::try_from(*num).expect("i64 can be converted to usize"))
        }
        FieldValue::Null => None,
        FieldValue::Float64(_)
        | FieldValue::List(_)
        | FieldValue::Enum(_)
        | FieldValue::Boolean(_)
        | FieldValue::String(_) => {
            panic!(
                "got field value {field_value:#?} in usize_from_field_value which should only ever get Int64, Uint64, or Null"
            )
        }
    }
}

/// If this IRFold has a filter on the folded element count, and that filter imposes
/// a max size that can be statically determined, return that max size so it can
/// be used for further optimizations. Otherwise, return None.
fn get_max_fold_count_limit(carrier: &mut QueryCarrier, fold: &IRFold) -> Option<usize> {
    let mut result: Option<usize> = None;

    let query_arguments = &carrier.query.as_ref().expect("query was not returned").arguments;
    for post_fold_filter in fold.post_filters.iter() {
        let next_limit = match post_fold_filter {
            Operation::Equals(FoldSpecificFieldKind::Count, Argument::Variable(var_ref))
            | Operation::LessThanOrEqual(
                FoldSpecificFieldKind::Count,
                Argument::Variable(var_ref),
            ) => {
                let variable_value =
                    usize_from_field_value(&query_arguments[&var_ref.variable_name])
                        .expect("for field value to be coercible to usize");
                Some(variable_value)
            }
            Operation::LessThan(FoldSpecificFieldKind::Count, Argument::Variable(var_ref)) => {
                let variable_value =
                    usize_from_field_value(&query_arguments[&var_ref.variable_name])
                        .expect("for field value to be coercible to usize");
                // saturating_sub() here is a safeguard against underflow: in principle,
                // we shouldn't see a comparison for "< 0", but if we do regardless, we'd prefer to
                // saturate to 0 rather than wrapping around. This check is an optimization and
                // is allowed to be more conservative than strictly necessary.
                // The later full application of filters ensures correctness.
                Some(variable_value.saturating_sub(1))
            }
            Operation::OneOf(FoldSpecificFieldKind::Count, Argument::Variable(var_ref)) => {
                match &query_arguments[&var_ref.variable_name] {
                    FieldValue::List(v) => v
                        .iter()
                        .map(|x| {
                            usize_from_field_value(x)
                                .expect("for field value to be coercible to usize")
                        })
                        .max(),
                    _ => unreachable!(),
                }
            }
            _ => None,
        };

        match (result, next_limit) {
            (None, _) => result = next_limit,
            (Some(l), Some(r)) if l > r => result = next_limit,
            _ => {}
        }
    }

    result
}

/// If this IRFold has a filter on the folded element count, and that filter imposes
/// a min size that can be statically determined, return that min size so it can
/// be used for further optimizations. Otherwise, return None.
fn get_min_fold_count_limit(carrier: &mut QueryCarrier, fold: &IRFold) -> Option<usize> {
    let mut result: Option<usize> = None;

    let query_arguments = &carrier.query.as_ref().expect("query was not returned").arguments;
    for post_fold_filter in fold.post_filters.iter() {
        let next_limit = match post_fold_filter {
            Operation::GreaterThanOrEqual(
                FoldSpecificFieldKind::Count,
                Argument::Variable(var_ref),
            ) => {
                let variable_value =
                    usize_from_field_value(&query_arguments[&var_ref.variable_name])
                        .expect("for field value to be coercible to usize");
                Some(variable_value)
            }
            Operation::GreaterThan(FoldSpecificFieldKind::Count, Argument::Variable(var_ref)) => {
                match &query_arguments[&var_ref.variable_name] {
                    // Clamping before adding one would incorrectly
                    // make `count > -1` request an element.
                    FieldValue::Int64(..0) => Some(0),
                    value => Some(
                        usize_from_field_value(value)
                            .expect("for field value to be coercible to usize")
                            .saturating_add(1),
                    ),
                }
            }
            // If we don't know how many elements of the fold are required
            // to satisfy this filter, fail early.
            _ => return None,
        };

        match (result, next_limit) {
            (None, _) => result = next_limit,
            (Some(l), Some(r)) if l < r => result = next_limit,
            _ => {}
        }
    }

    result
}

fn collect_fold_elements<'query, Vertex: Clone + Debug + 'query>(
    mut iterator: ContextIterator<'query, Vertex>,
    max_fold_count_limit: &Option<usize>,
    min_fold_count_limit: &Option<usize>,
) -> Option<Vec<DataContext<Vertex>>> {
    // If we must collect the fold up to our upperbound of `max_fold_count_limit`,
    // then we won't use our lowerbound of `min_fold_count_limit`, as by definition
    // the upperbound will be larger than the lowerbound.
    if let Some(max_fold_count_limit) = max_fold_count_limit {
        // If this fold has more than `max_fold_count_limit` elements,
        // it will get filtered out by a post-fold filter.
        // Pulling elements from `iterator` causes computations and data fetches to happen,
        // and as an optimization we'd like to stop pulling elements as soon as possible.
        // As soon as we've pulled `max_fold_count_limit + 1` elements,
        // we know that this fold is going to get filtered out, so we might as well
        // stop materializing its elements early. Limit the max allocation size since
        // it might not always be fully used.
        let mut fold_elements = Vec::with_capacity((*max_fold_count_limit).min(16));

        let mut stopped_early = false;
        for _ in 0..*max_fold_count_limit {
            if let Some(element) = iterator.next() {
                fold_elements.push(element);
            } else {
                stopped_early = true;
                break;
            }
        }

        if !stopped_early && iterator.next().is_some() {
            // There are more elements than the max size allowed by the filters on this fold.
            // It's going to get filtered out anyway, so we can avoid materializing the rest.
            return None;
        }

        Some(fold_elements)
    } else {
        let collected = match min_fold_count_limit {
            // Some queries may be able to be optimized by only partially expanding the fold,
            // just enough to check any filters that may be applied to the fold count.
            Some(min_fold_count_limit) => iterator.take(*min_fold_count_limit).collect(),
            // We weren't able to find any early-termination condition for materializing the fold,
            // so materialize the whole thing and return it.
            _ => iterator.collect(),
        };

        Some(collected)
    }
}

/// Whether this component or any nested fold produces an output.
///
/// Property outputs are stored in `component.outputs`, while outputs of transformations
/// such as count are stored in `fold_specific_outputs`. Ordinary edges stay within
/// a component; only folds introduce child components.
fn component_has_outputs(component: &IRQueryComponent) -> bool {
    !component.outputs.is_empty()
        || component.folds.values().any(|fold| {
            !fold.fold_specific_outputs.is_empty() || component_has_outputs(&fold.component)
        })
}

/// Returns `None` if `peek()` finds no remaining parent contexts.
/// `Some` can still yield nothing if we didn't call `peek()`
/// or the post-fold filters reject every remaining context.
///
/// Pass the same `can_peek` from [`compute_component()`] to each fold
/// in that call. The first fold to call `peek()` clears the flag.
///
/// Limiting peeks to the first eligible fold is a performance heuristic.
/// Later folds could also peek without changing the query results,
/// but each would need space to buffer a context. The increased memory pressure
/// vs the ability to prune earlier is a tradeoff, and we may explore it more in the future.
#[allow(unused_variables)]
fn compute_fold<'query, AdapterT: Adapter<'query> + 'query>(
    adapter: &Arc<AdapterT>,
    carrier: &mut QueryCarrier,
    parent_component: &IRQueryComponent,
    fold: &Arc<IRFold>,
    mut active_vid: Vid,
    mut iterator: ContextIterator<'query, AdapterT::Vertex>,
    can_peek: &mut bool,
) -> Option<ContextIterator<'query, AdapterT::Vertex>> {
    let source_type = &parent_component.vertices[&fold.from_vid].type_name;

    // Get any imported tag values needed inside the fold component or one of its subcomponents.
    for imported_field in fold.imported_tags.iter() {
        match &imported_field {
            FieldRef::ContextField(field) => {
                let vertex_id = field.vertex_id;
                let activated_vertex_iterator = activate_if_needed(iterator, active_vid, vertex_id);
                active_vid = vertex_id;

                let field_vertex = &parent_component.vertices[&field.vertex_id];
                let type_name = &field_vertex.type_name;

                let query = carrier.query.take().expect("query was not returned");
                let resolve_info = ResolveInfo::new(query, vertex_id, true);

                let context_and_value_iterator = adapter.resolve_property(
                    activated_vertex_iterator,
                    type_name,
                    &field.field_name,
                    &resolve_info,
                );
                carrier.query = Some(resolve_info.into_inner());

                let cloned_field = imported_field.clone();
                iterator = Box::new(context_and_value_iterator.map(move |(mut context, value)| {
                    // Check whether the tagged value is coming from an `@optional` scope
                    // that did not exist, in order to satisfy its filtering semantics.
                    let tag_value = if context.active_vertex.is_some() {
                        TaggedValue::Some(value)
                    } else {
                        TaggedValue::NonexistentOptional
                    };
                    context.import_tag(cloned_field.clone(), tag_value);
                    context
                }));
            }
            FieldRef::FoldSpecificField(fold_specific_field) => {
                let cloned_field = imported_field.clone();
                let fold_eid = fold_specific_field.fold_eid;
                iterator = Box::new(
                    compute_fold_specific_field_with_separate_value(
                        fold_specific_field.fold_eid,
                        &fold_specific_field.kind,
                        iterator,
                    )
                    .map(move |(mut ctx, tagged_value)| {
                        ctx.import_tag(cloned_field.clone(), tagged_value);
                        ctx
                    }),
                );
            }
        }
    }

    // Get the initial vertices inside the folded scope.
    let activated_vertex_iterator = activate_if_needed(iterator, active_vid, fold.from_vid);

    let query = carrier.query.take().expect("query was not returned");
    let resolve_info = ResolveEdgeInfo::new(query, fold.from_vid, fold.to_vid, fold.eid);

    let edge_iterator = adapter.resolve_neighbors(
        activated_vertex_iterator,
        source_type,
        &fold.edge_name,
        &fold.parameters,
        &resolve_info,
    );
    carrier.query = Some(resolve_info.into_inner());

    // Materialize the full fold data.
    // These values are moved into the closure.
    let cloned_adapter = adapter.clone();
    let mut cloned_carrier = carrier.clone();
    let max_fold_size = get_max_fold_count_limit(carrier, fold.as_ref());
    let has_element_outputs = component_has_outputs(&fold.component);
    let has_outputs_in_fold = has_element_outputs || !fold.fold_specific_outputs.is_empty();

    // Queries that do not observe the fold count nor any fold contents may be able to
    // be optimized by only partially expanding the fold, just enough to check any filters
    // that may be applied to the fold count.
    //
    // For example, if `@filter(op: ">", value: ["$ten"])` is our only filter on the count
    // of the fold, we can stop computing the rest of the fold after seeing we have 11 elements.
    //
    // Of course this is only valid if there's no upper bound on the fold size we have to check.
    let min_fold_size = if has_outputs_in_fold || max_fold_size.is_some() {
        None
    } else {
        get_min_fold_count_limit(carrier, fold.as_ref()).filter(|_| {
            // A tag on this fold's count is defined in `parent_component`, outside the fold's
            // body. Tags are consumed only by filters, so every legal use is in one of three places:
            // 1. A vertex filter in `parent_component`.
            // 2. A count filter (`post_filters`) on a fold in `parent_component`.
            // 3. A filter inside a child fold's component or any of its descendants.
            //    The frontend records these uses in that child's `imported_tags`,
            //    even when the consumer is several folds deeper.
            //
            // Ordinary edges stay in the same component, and tag scope forbids uses outside
            // the defining component and its descendants. These cases therefore cover every
            // legal consumer without searching ancestors or recursively inspecting descendants.
            // Such uses need the full count, and prevent early termination as a result.
            let has_tag_on_fold_count = parent_component
                // Case 1: vertex filters in the defining component.
                .vertices
                .values()
                .flat_map(|vertex| &vertex.filters)
                .map(|filter| filter.right())
                // Case 2: count filters on folds in the defining component.
                .chain(
                    parent_component
                        .folds
                        .values()
                        .flat_map(|fold| &fold.post_filters)
                        .map(|filter| filter.right()),
                )
                .filter_map(|rhs| rhs.and_then(Argument::as_tag))
                // Case 3: imports for consumers inside child folds or their descendants.
                .chain(parent_component.folds.values().flat_map(|fold| &fold.imported_tags))
                .any(|tag| {
                    let FieldRef::FoldSpecificField(tagged_fold_count) = tag else {
                        return false;
                    };

                    tagged_fold_count.fold_eid == fold.eid
                        && tagged_fold_count.kind == FoldSpecificFieldKind::Count
                });

            !has_tag_on_fold_count
        })
    };

    let moved_fold = fold.clone();
    let folded_iterator = edge_iterator.filter_map(move |(mut context, neighbors)| {
        // Check whether this @fold is inside an @optional that doesn't exist.
        // This is not the same as having zero elements: nonexistent != empty.
        let fold_elements = if context.active_vertex.is_some() {
            let imported_tags =
                context.extras.as_ref().and_then(|extras| extras.imported_tags.clone());

            let neighbor_contexts = Box::new(neighbors.map(move |x| {
                let mut ctx = DataContext::new(Some(x));
                if let Some(tags) = &imported_tags {
                    ctx.extras.get_or_insert_default().imported_tags = Some(tags.clone());
                }
                ctx
            }));

            // Each fold element records its vertices by `Vid` but doesn't mark
            // which `Vid` is active. `compute_component()` guarantees that every
            // element ends at `final_active_vid(&fold.component)`, regardless
            // of the parent context. We can therefore compute that `Vid` once
            // outside this closure when preparing outputs.
            let (computed_iterator, _) = compute_component(
                &cloned_adapter,
                &mut cloned_carrier,
                &moved_fold.component,
                neighbor_contexts,
                // Peeking is almost always valid in a fold, except in one special case
                // where the fold has only trivially satisfied count filters
                // (e.g. `count >= 0` or `count > -1`), no outputs, and no tag on its count.
                // Peeking in that case would be a laziness violation, because the fold
                // would otherwise request no elements. Ensure we skip that narrow case.
                min_fold_size != Some(0),
            );

            // N.B.: Note the `?` at the end here!
            //       This lets us early-discard folds that failed a post-processing filter.
            Some(collect_fold_elements(computed_iterator, &max_fold_size, &min_fold_size)?)
        } else {
            None
        };

        let extras = context.extras.get_or_insert_default();
        extras
            .folded_contexts
            .insert_or_error(moved_fold.eid, fold_elements)
            .expect("fold already computed");

        // Remove no-longer-needed imported tags.
        extras.remove_imports(&moved_fold.imported_tags);

        Some(context)
    });

    // If allowed, peek so we can return `None` if no parent contexts remain.
    //
    // `collect_fold_elements()` already filters out contexts whose fold count
    // exceeds the upper bound. Call `peekable()` before boxing so the iterator
    // and the buffered context share one allocation.
    //
    // Each `Peekable` reserves space for a context. Use at most one per call
    // to `compute_component()`, and only when we could skip computing
    // count limits and checking for outputs in a later fold.
    //
    // The check for a later fold is only a heuristic, not a correctness criterion.
    // In principle, we could remove it entirely, or broaden it to also allow peeking
    // when there are subsequent ordinary edges, not just folds.
    // However, peeking has a cost when we find a context and can't skip any setup.
    // The current tradeoff works well on our benchmarks (e.g. `cargo-semver-checks`).
    // More benchmarking on more use cases may help us refine our choices in the future.
    let mut post_filtered_iterator: ContextIterator<'query, _> = if *can_peek
        && max_fold_size.is_some()
        && parent_component.folds.keys().next_back() != Some(&fold.eid)
    {
        *can_peek = false;
        let mut contexts = folded_iterator.peekable();
        contexts.peek()?;
        Box::new(contexts)
    } else {
        Box::new(folded_iterator)
    };

    // Even the peeked (buffered) context must pass the post-fold filters.
    // For example, `count = 1` sets an upper bound of 1 but still filters out a count of 0.
    for post_fold_filter in fold.post_filters.iter() {
        post_filtered_iterator = apply_fold_specific_filter(
            adapter.as_ref(),
            carrier,
            parent_component,
            fold.as_ref(),
            post_fold_filter,
            post_filtered_iterator,
        );
    }

    if !has_outputs_in_fold {
        return Some(post_filtered_iterator);
    }

    // We store fold elements exactly as `compute_component()` yields them.
    // Post-fold filters operate on the parent context, so each element
    // still has the component's final `Vid` active when we resolve its outputs.
    let mut inputs_for_direct_component_outputs = (!fold.component.outputs.is_empty())
        .then(|| (adapter.clone(), carrier.clone(), final_active_vid(&fold.component)));

    // Compute the outputs from this fold.
    let fold = fold.clone();
    let final_iterator = post_filtered_iterator.map(move |mut ctx| {
        // The closure already captures `fold`. Read its `eid` and `from_vid`
        // here to avoid capturing separate copies.
        let fold_eid = fold.eid;
        let expanding_from_vid = fold.from_vid;

        let extras = ctx.extras.as_mut().expect("missing fold");

        // If an enclosing `@optional` left this fold without a source vertex,
        // all its outputs are `null`, including its count.
        // With a source but no elements, this fold's count is `0` while
        // all outputs inside the fold (including nested counts) are empty lists.
        let fold_elements = extras
            .folded_contexts
            .get_mut(&fold_eid)
            .expect("fold elements were recorded before computing outputs");
        let source_exists = fold_elements.is_some();
        debug_assert_eq!(
            // Two ways to check if the `@fold` is inside an `@optional` that didn't exist:
            ctx.vertices[&expanding_from_vid].is_some(),
            source_exists,
            "`vertices` and `folded_contexts` disagree on whether fold {fold_eid:?} \
             had a source vertex at {expanding_from_vid:?}: {ctx:?}",
        );

        // Add any fold-specific field outputs to the context's folded values.
        for (output_name, fold_specific_field) in &fold.fold_specific_outputs {
            let value = fold_elements.as_ref().map(|elements| match fold_specific_field {
                FoldSpecificFieldKind::Count => {
                    ValueOrVec::Value(FieldValue::Uint64(elements.len() as u64))
                }
            });
            extras
                .folded_values
                .insert_or_error((fold_eid, output_name.clone()), value)
                .expect("this fold output was already computed");
        }

        // Any fold-specific outputs for this fold were handled above.
        // Only property outputs and outputs from nested folds need
        // one list entry per element of this fold.
        if !has_element_outputs {
            return ctx;
        }

        let outputs = &fold.component.outputs;

        // Set the defaults directly to avoid unnecessary adapter calls.
        // Even with an empty iterator, `resolve_output_properties()` calls
        // `resolve_property()` once per property output.
        let Some(elements) = fold_elements.as_mut().filter(|elements| !elements.is_empty()) else {
            // This fold is either empty (`Some(vec![])`) or non-existent (`None`).
            // Initialize the correct default value based on which of those two is the case.
            let default_value = source_exists.then(|| ValueOrVec::Vec(Vec::new()));
            for name in outputs.keys() {
                extras
                    .folded_values
                    .insert_or_error((fold_eid, name.clone()), default_value.clone())
                    .expect("this fold output was already computed");
            }

            // With no elements to supply nested output names in `folded_values`,
            // walk the query to set defaults at every depth.
            let mut queue: Vec<_> = fold.component.folds.values().collect();
            while let Some(inner_fold) = queue.pop() {
                for name in inner_fold
                    .fold_specific_outputs
                    .keys()
                    .chain(inner_fold.component.outputs.keys())
                {
                    extras
                        .folded_values
                        .insert_or_error((inner_fold.eid, name.clone()), default_value.clone())
                        .expect("this fold output was already computed");
                }
                queue.extend(inner_fold.component.folds.values());
            }
            return ctx;
        };

        let element_count = elements.len();
        let mut columns: Vec<_> =
            (0..outputs.len()).map(|_| Vec::with_capacity(element_count)).collect();

        if let Some((adapter, carrier, active_vid)) = &mut inputs_for_direct_component_outputs {
            // Later filters can use the length of `elements` as the fold count.
            // The output iterator must be valid for `'query`, so it can't borrow
            // from `ctx`. Since property resolvers return every context in order,
            // we can move the elements out and put them back without cloning them.
            let (output_iterator, last_output_vid) = resolve_output_properties(
                adapter.as_ref(),
                carrier,
                &fold.component,
                *active_vid,
                Box::new(std::mem::take(elements).into_iter()),
            );

            elements.reserve_exact(element_count);

            // `DataContext::map()` on the parent also visits each element's active vertex.
            // If resolving outputs changed the active `Vid`, restore the traversal's
            // final `Vid`, even if `@optional` left that vertex missing.
            for mut folded_context in
                activate_if_needed(output_iterator, last_output_vid, *active_vid)
            {
                // `resolve_output_properties()` produces values in the same order
                // that `outputs.keys()` visits output names, including aliases.
                // That lets us fill the columns here and name them by position below.
                // The length check rules out silent truncation by `zip()`.
                assert_eq!(folded_context.values.len(), columns.len());
                for (column, value) in
                    columns.iter_mut().zip(std::mem::take(&mut folded_context.values))
                {
                    column.push(ValueOrVec::Value(value));
                }
                // Put the context back, since earlier we used `std::mem::take`
                // to take it from `elements`.
                elements.push(folded_context);
            }
            debug_assert_eq!(elements.len(), element_count);
        }

        let mut nested_columns = BTreeMap::new();
        if !fold.component.folds.is_empty() {
            for folded_context in elements {
                assert!(folded_context.values.is_empty());
                let element_extras = folded_context.extras.as_mut().expect("missing nested fold");
                // Each element has an entry for every nested output.
                // A missing source contributes `null` so later values stay aligned.
                for (key, value) in std::mem::take(&mut element_extras.folded_values) {
                    nested_columns
                        .entry(key)
                        .or_insert_with(|| Vec::with_capacity(element_count))
                        .push(value.unwrap_or(ValueOrVec::Value(FieldValue::Null)));
                }
            }
        }

        let direct_columns =
            outputs.keys().zip(columns).map(|(name, column)| ((fold_eid, name.clone()), column));
        for (key, column) in direct_columns.chain(nested_columns) {
            extras
                .folded_values
                .insert_or_error(key, Some(ValueOrVec::Vec(column)))
                .expect("this fold output was already computed");
        }

        ctx
    });

    Some(Box::new(final_iterator))
}

fn apply_local_field_filter<'query, AdapterT: Adapter<'query>>(
    adapter: &AdapterT,
    carrier: &mut QueryCarrier,
    component: &IRQueryComponent,
    current_vid: Vid,
    filter: &Operation<LocalField, Argument>,
    iterator: ContextIterator<'query, AdapterT::Vertex>,
) -> ContextIterator<'query, AdapterT::Vertex> {
    let local_field = filter.left();
    let field_iterator = compute_local_field_with_separate_value(
        adapter,
        carrier,
        component,
        current_vid,
        local_field,
        iterator,
    );

    apply_filter(
        adapter,
        carrier,
        component,
        current_vid,
        &filter.map(|_| (), |r| r),
        field_iterator,
    )
}

fn apply_fold_specific_filter<'query, AdapterT: Adapter<'query>>(
    adapter: &AdapterT,
    carrier: &mut QueryCarrier,
    component: &IRQueryComponent,
    fold: &IRFold,
    filter: &Operation<FoldSpecificFieldKind, Argument>,
    iterator: ContextIterator<'query, AdapterT::Vertex>,
) -> ContextIterator<'query, AdapterT::Vertex> {
    let fold_specific_field = filter.left();
    let field_iterator = Box::new(
        compute_fold_specific_field_with_separate_value(fold.eid, fold_specific_field, iterator)
            .map(|(ctx, tagged_value)| {
                let value = match tagged_value {
                    TaggedValue::Some(value) => value,
                    TaggedValue::NonexistentOptional => {
                        // This `@fold` is inside a non-existent `@optional` block.
                        // There's no data here.
                        debug_assert!(ctx.within_nonexistent_optional());
                        FieldValue::Null
                    }
                };
                (ctx, value)
            }),
    );

    apply_filter(
        adapter,
        carrier,
        component,
        fold.from_vid,
        &filter.map(|_| (), |r| r),
        field_iterator,
    )
}

/// Resolves a tag on a vertex already recorded in this component's contexts.
///
/// Not for folds' imported tags. Callers read those directly from [`DataContext`] because
/// the corresponding vertices belong to an enclosing component, not their own.
pub(super) fn compute_context_field_with_separate_value<
    'query,
    AdapterT: Adapter<'query>,
    V: AsVertex<AdapterT::Vertex> + 'query,
>(
    adapter: &AdapterT,
    carrier: &mut QueryCarrier,
    component: &IRQueryComponent,
    context_field: &ContextField,
    iterator: Box<dyn Iterator<Item = DataContext<V>> + 'query>,
) -> Box<dyn Iterator<Item = (DataContext<V>, TaggedValue)> + 'query> {
    let vertex_id = context_field.vertex_id;

    let moved_iterator = iterator.map(move |mut context| {
        context
            .extras
            .get_or_insert_default()
            .suspended_vertices
            .push(context.active_vertex.take());
        context.activate_vertex(&vertex_id)
    });

    let type_name = &component.vertices[&vertex_id].type_name;
    let query = carrier.query.take().expect("query was not returned");
    let resolve_info = ResolveInfo::new(query, vertex_id, true);

    let context_and_value_iterator = adapter
        .resolve_property(
            Box::new(moved_iterator),
            type_name,
            &context_field.field_name,
            &resolve_info,
        )
        .map(|(mut context, value)| {
            let tagged_value = if context.active_vertex.is_some() {
                TaggedValue::Some(value)
            } else {
                // The value is coming from an @optional scope that didn't exist.
                TaggedValue::NonexistentOptional
            };

            // Make sure that the context has the same "current" token
            // as before evaluating the context field.
            let old_current_token = context.pop_suspended_vertex();
            (context.move_to_vertex(old_current_token), tagged_value)
        });
    carrier.query = Some(resolve_info.into_inner());

    Box::new(context_and_value_iterator)
}

pub(super) fn compute_fold_specific_field_with_separate_value<
    'query,
    Vertex: Clone + Debug + 'query,
>(
    fold_eid: Eid,
    fold_specific_field: &FoldSpecificFieldKind,
    iterator: ContextIterator<'query, Vertex>,
) -> impl Iterator<Item = (DataContext<Vertex>, TaggedValue)> + 'query + use<'query, Vertex> {
    match fold_specific_field {
        FoldSpecificFieldKind::Count => iterator.map(move |ctx| {
            // TODO: Ensure output type inference handles this correctly too...
            let folded_contexts =
                ctx.extras.as_ref().expect("missing fold").folded_contexts[&fold_eid].as_ref();
            let value = match folded_contexts {
                None => TaggedValue::NonexistentOptional,
                Some(v) => TaggedValue::Some(FieldValue::Uint64(v.len() as u64)),
            };
            (ctx, value)
        }),
    }
}

pub(super) fn compute_local_field_with_separate_value<'query, AdapterT: Adapter<'query>>(
    adapter: &AdapterT,
    carrier: &mut QueryCarrier,
    component: &IRQueryComponent,
    current_vid: Vid,
    local_field: &LocalField,
    iterator: ContextIterator<'query, AdapterT::Vertex>,
) -> ContextOutcomeIterator<'query, AdapterT::Vertex, FieldValue> {
    let type_name = &component.vertices[&current_vid].type_name;
    let query = carrier.query.take().expect("query was not returned");
    let resolve_info = ResolveInfo::new(query, current_vid, true);

    let context_and_value_iterator =
        adapter.resolve_property(iterator, type_name, &local_field.field_name, &resolve_info);
    carrier.query = Some(resolve_info.into_inner());

    context_and_value_iterator
}

/// Progress through a neighbor iterator between calls to [`EdgeExpander::next()`].
enum ExpansionState {
    /// Before the first poll for an ordinary edge.
    /// `is_optional` records whether this edge has `@optional`.
    FirstOrdinary { is_optional: bool },

    /// Before the first poll for one step of `@recurse`.
    FirstRecursive,

    /// The most recent poll yielded a neighbor, possibly the last one.
    AfterFirst,

    /// The neighbor iterator has returned `None`.
    Ended,
}

/// Expands an edge from one source context. Only the first call to `next()`
/// needs to distinguish an ordinary edge from a recursive step.
struct EdgeExpander<'query, Vertex: Clone + Debug + 'query> {
    /// Initially holds the source context, even if it has no active vertex.
    ///
    /// In [`ExpansionState::AfterFirst`], this field is `None` if the neighbor
    /// iterator's `size_hint()` ruled out further neighbors. Otherwise it holds
    /// the original source for an ordinary edge or, for `@recurse`, a base
    /// with neither an active vertex nor piggybacked ancestors.
    ///
    /// In [`ExpansionState::Ended`], this field is always `None`.
    context: Option<DataContext<Vertex>>,

    neighbors: VertexIterator<'query, Vertex>,
    state: ExpansionState,
}

impl<'query, Vertex: Clone + Debug + 'query> EdgeExpander<'query, Vertex> {
    fn ordinary(
        context: DataContext<Vertex>,
        neighbors: VertexIterator<'query, Vertex>,
        is_optional: bool,
    ) -> Self {
        Self {
            context: Some(context),
            neighbors,
            state: ExpansionState::FirstOrdinary { is_optional },
        }
    }

    fn recursive(context: DataContext<Vertex>, neighbors: VertexIterator<'query, Vertex>) -> Self {
        Self { context: Some(context), neighbors, state: ExpansionState::FirstRecursive }
    }

    /// Enters [`ExpansionState::Ended`] when the neighbor iterator first returns `None`.
    ///
    /// Can return `Some` only in some cases where the iterator never yielded a neighbor.
    /// For example, `@optional` preserves the row with a missing vertex when there
    /// are no neighbors. If neighbors exist but filters reject them all, the row
    /// is dropped.
    fn finish(&mut self) -> Option<DataContext<Vertex>> {
        let context = self.context.take();
        match std::mem::replace(&mut self.state, ExpansionState::Ended) {
            ExpansionState::FirstOrdinary { is_optional } => {
                let context = context.expect("missing edge source");

                // A missing vertex from an earlier `@optional` propagates through
                // required edges too. If the source vertex exists, this edge
                // must itself be optional to preserve the row.
                if context.active_vertex.is_none() || is_optional {
                    Some(context.move_to_vertex(None))
                } else {
                    None
                }
            }
            // `@recurse` includes the source even when it has no neighbors.
            // Preserve any suspended vertex and attached ancestors for
            // `post_process_recursive_expansion()`.
            ExpansionState::FirstRecursive => context,
            ExpansionState::AfterFirst | ExpansionState::Ended => None,
        }
    }

    fn first_recursive_neighbor(
        &mut self,
        vertex: Vertex,
        is_known_last: bool,
    ) -> DataContext<Vertex> {
        let context = self.context.take().expect("missing recursive edge source");

        // `@recurse` includes the source, so even a sole neighbor needs its own
        // context. Only the first neighbor carries the suspended source.
        if !is_known_last {
            // Later neighbors supply their own vertices. Splitting leaves any
            // ancestors attached to the source so we emit them only once.
            self.context = Some(context.split_and_move_to_vertex(None));
        }

        // After the final step, `post_process_recursive_expansion()` yields
        // any attached ancestors, then the source, then this neighbor.
        let mut neighbor_context = context.split_and_move_to_vertex(Some(vertex));
        neighbor_context.extras.get_or_insert_default().piggyback =
            Some(vec![context.ensure_suspended()]);
        neighbor_context
    }
}

impl<'query, Vertex: Clone + Debug + 'query> Iterator for EdgeExpander<'query, Vertex> {
    type Item = DataContext<Vertex>;

    fn next(&mut self) -> Option<Self::Item> {
        if matches!(self.state, ExpansionState::Ended) {
            return None;
        }

        let Some(vertex) = self.neighbors.next() else {
            return self.finish();
        };

        // A zero upper bound identifies the last neighbor without reading ahead.
        // The adapter can observe the call to `neighbors.next()` that returns `None`.
        // We still make that call if the caller asks for another result.
        let is_known_last = self.neighbors.size_hint().1 == Some(0);
        let context =
            self.context.as_ref().expect("neighbor iterator exceeded its size_hint() upper bound");
        if !matches!(self.state, ExpansionState::AfterFirst) {
            // If the source has no active vertex, `resolve_neighbors()` must
            // supply an empty neighbor iterator. Check on the first neighbor
            // because the base for recursive siblings has no active vertex by design.
            assert!(context.active_vertex.is_some());

            let first = std::mem::replace(&mut self.state, ExpansionState::AfterFirst);
            if matches!(first, ExpansionState::FirstRecursive) {
                return Some(self.first_recursive_neighbor(vertex, is_known_last));
            }
        }

        // Moving avoids cloning but preserves any piggybacked ancestors.
        // `post_process_recursive_expansion()` unpacks them before ordinary
        // edges can see them. The base for recursive siblings was created
        // without them.
        if is_known_last {
            let base = self.context.take().expect("missing neighbor base");
            Some(base.move_to_vertex(Some(vertex)))
        } else {
            Some(context.split_and_move_to_vertex(Some(vertex)))
        }
    }
}

fn expand_edge<'query, AdapterT: Adapter<'query>>(
    adapter: &AdapterT,
    carrier: &mut QueryCarrier,
    component: &IRQueryComponent,
    edge: &IREdge,
    active_vid: Vid,
    iterator: ContextIterator<'query, AdapterT::Vertex>,
) -> ContextIterator<'query, AdapterT::Vertex> {
    let source_type = &component.vertices[&edge.from_vid].type_name;
    let expanding_to = &component.vertices[&edge.to_vid];
    debug_assert_eq!(expanding_to.vid, edge.to_vid);

    let expanded_iterator = if let Some(recursive) = &edge.recursive {
        let iterator = activate_for_recursion(iterator, active_vid, edge.from_vid);
        expand_recursive_edge(
            adapter,
            carrier,
            edge,
            recursive,
            source_type,
            expanding_to,
            iterator,
        )
    } else {
        let iterator = activate_if_needed(iterator, active_vid, edge.from_vid);
        let neighbors = resolve_edge_neighbors(adapter, carrier, edge, source_type, iterator);
        let is_optional = edge.optional;
        Box::new(neighbors.flat_map(move |(context, neighbor_iterator)| {
            EdgeExpander::ordinary(context, neighbor_iterator, is_optional)
        }))
    };

    perform_entry_into_new_vertex(adapter, carrier, component, expanding_to, expanded_iterator)
}

/// Each step of `@recurse` uses the same `IREdge` and vertex IDs, but
/// `source_type` can change. Later steps start at the previous step's
/// endpoint, after any implicit coercion needed to follow the edge again.
fn resolve_edge_neighbors<'query, AdapterT: Adapter<'query>>(
    adapter: &AdapterT,
    carrier: &mut QueryCarrier,
    edge: &IREdge,
    source_type: &Arc<str>,
    iterator: ContextIterator<'query, AdapterT::Vertex>,
) -> ContextOutcomeIterator<'query, AdapterT::Vertex, VertexIterator<'query, AdapterT::Vertex>> {
    let query = carrier.query.take().expect("query was not returned");
    let resolve_info = ResolveEdgeInfo::new(query, edge.from_vid, edge.to_vid, edge.eid);
    let neighbors = adapter.resolve_neighbors(
        iterator,
        source_type,
        &edge.edge_name,
        &edge.parameters,
        &resolve_info,
    );
    carrier.query = Some(resolve_info.into_inner());
    neighbors
}

/// Apply all the operations needed at entry into a new vertex:
/// - coerce the type, if needed
/// - apply all local filters
/// - record the vertex at this Vid in the context
fn perform_entry_into_new_vertex<'query, AdapterT: Adapter<'query>>(
    adapter: &AdapterT,
    carrier: &mut QueryCarrier,
    component: &IRQueryComponent,
    vertex: &IRVertex,
    iterator: ContextIterator<'query, AdapterT::Vertex>,
) -> ContextIterator<'query, AdapterT::Vertex> {
    let vertex_id = vertex.vid;
    let mut iterator = coerce_if_needed(adapter, carrier, vertex, iterator);
    for filter_expr in vertex.filters.iter() {
        iterator =
            apply_local_field_filter(adapter, carrier, component, vertex_id, filter_expr, iterator);
    }
    Box::new(iterator.map(move |mut x| {
        x.record_vertex(vertex_id);
        x
    }))
}

fn activate_for_recursion<'query, V: Clone + Debug + 'query>(
    iterator: ContextIterator<'query, V>,
    active_vid: Vid,
    source_vid: Vid,
) -> ContextIterator<'query, V> {
    // `@recurse` includes its source even when the source is missing.
    // `ensure_unsuspended()` pops one entry for every result with no active
    // vertex. `ensure_suspended()` saves only present vertices, so we must
    // save `None` ourselves for a missing source.
    fn mark_missing_source<V>(mut context: DataContext<V>) -> DataContext<V> {
        if context.active_vertex.is_none() {
            context.extras.get_or_insert_default().suspended_vertices.push(None);
        }
        context
    }

    // Using `activate_if_needed()` here would allocate a second box
    // when switching vertices.
    if active_vid == source_vid {
        Box::new(iterator.map(mark_missing_source))
    } else {
        let activated = iterator.map(move |context| context.activate_vertex(&source_vid));
        Box::new(activated.map(mark_missing_source))
    }
}

fn expand_recursive_edge<'query, AdapterT: Adapter<'query>>(
    adapter: &AdapterT,
    carrier: &mut QueryCarrier,
    edge: &IREdge,
    recursive: &Recursive,
    source_type: &Arc<str>,
    expanding_to: &IRVertex,
    iterator: ContextIterator<'query, AdapterT::Vertex>,
) -> ContextIterator<'query, AdapterT::Vertex> {
    let max_depth = usize::from(recursive.depth);
    let mut recursion_iterator =
        perform_one_recursive_edge_expansion(adapter, carrier, edge, source_type, iterator);

    let edge_endpoint_type =
        expanding_to.coerced_from_type.as_ref().unwrap_or(&expanding_to.type_name);
    let recursing_from = recursive.coerce_to.as_ref().unwrap_or(edge_endpoint_type);

    for _ in 2..=max_depth {
        if let Some(coerce_to) = recursive.coerce_to.as_ref() {
            let query = carrier.query.take().expect("query was not returned");
            let resolve_info = ResolveInfo::new(query, edge.from_vid, false);

            let coercion_iter = adapter.resolve_coercion(
                recursion_iterator,
                edge_endpoint_type,
                coerce_to,
                &resolve_info,
            );
            carrier.query = Some(resolve_info.into_inner());

            // This coercion is unusual since it doesn't discard elements that can't be coerced.
            // This is because we still want to produce those elements, and we simply want to
            // not continue recursing deeper through them since they don't have the edge we need.
            recursion_iterator =
                Box::new(coercion_iter.map(
                    |(ctx, can_coerce)| {
                        if can_coerce { ctx } else { ctx.ensure_suspended() }
                    },
                ));
        }

        recursion_iterator = perform_one_recursive_edge_expansion(
            adapter,
            carrier,
            edge,
            recursing_from,
            recursion_iterator,
        );
    }

    post_process_recursive_expansion(recursion_iterator)
}

fn perform_one_recursive_edge_expansion<'query, AdapterT: Adapter<'query>>(
    adapter: &AdapterT,
    carrier: &mut QueryCarrier,
    edge: &IREdge,
    source_type: &Arc<str>,
    iterator: ContextIterator<'query, AdapterT::Vertex>,
) -> ContextIterator<'query, AdapterT::Vertex> {
    let neighbors = resolve_edge_neighbors(adapter, carrier, edge, source_type, iterator);
    Box::new(neighbors.flat_map(|(context, neighbor_iterator)| {
        EdgeExpander::recursive(context, neighbor_iterator)
    }))
}

fn unpack_piggyback<Vertex: Debug + Clone>(
    context: DataContext<Vertex>,
) -> Vec<DataContext<Vertex>> {
    let mut result = Default::default();

    unpack_piggyback_inner(&mut result, context);

    result
}

fn unpack_piggyback_inner<Vertex: Debug + Clone>(
    output: &mut Vec<DataContext<Vertex>>,
    mut context: DataContext<Vertex>,
) {
    if let Some(piggyback) = context.extras.as_mut().and_then(|extras| extras.piggyback.take()) {
        for ctx in piggyback {
            unpack_piggyback_inner(output, ctx);
        }
    }

    output.push(context);
}

fn post_process_recursive_expansion<'query, Vertex: Clone + Debug + 'query>(
    iterator: ContextIterator<'query, Vertex>,
) -> ContextIterator<'query, Vertex> {
    Box::new(iterator.flat_map(|context| unpack_piggyback(context)).map(|context| {
        assert!(context.extras.as_ref().is_none_or(|extras| extras.piggyback.is_none()));
        context.ensure_unsuspended()
    }))
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        fs,
        path::{Path, PathBuf},
        sync::Arc,
    };

    use trustfall_filetests_macros::parameterize;

    use crate::{
        interpreter::{InterpretedQuery, error::QueryArgumentsError},
        ir::{FieldValue, IndexedQuery},
        test_types::{TestIRQueryResult, TestInterpreterOutputData},
    };

    #[parameterize("trustfall_core/test_data/tests/valid_queries")]
    fn parameterized_output_metadata_tester(base: &Path, stem: &str) {
        let mut input_path = PathBuf::from(base);
        input_path.push(format!("{stem}.ir.ron"));

        let input_data = fs::read_to_string(input_path).unwrap();
        let test_query: TestIRQueryResult = ron::from_str(&input_data).unwrap();
        let test_query = test_query.unwrap();

        let mut check_path = PathBuf::from(base);
        check_path.push(format!("{stem}.output.ron"));
        let check_data = fs::read_to_string(check_path).unwrap();
        let expected_output_data: TestInterpreterOutputData = ron::from_str(&check_data).unwrap();

        let indexed_query: IndexedQuery =
            test_query.ir_query.try_into().expect("failed to create IndexedQuery");
        assert_eq!(expected_output_data.outputs, indexed_query.outputs);
    }

    #[parameterize("trustfall_core/test_data/tests/execution_errors")]
    fn parameterized_execution_error_tester(base: &Path, stem: &str) {
        let mut input_path = PathBuf::from(base);
        input_path.push(format!("{stem}.ir.ron"));

        let mut check_path = PathBuf::from(base);
        check_path.push(format!("{stem}.exec-error.ron"));
        let check_data = fs::read_to_string(check_path).unwrap();

        let input_data = fs::read_to_string(input_path).unwrap();
        let test_query: TestIRQueryResult = ron::from_str(&input_data).unwrap();
        let test_query = test_query.unwrap();

        let arguments: BTreeMap<Arc<str>, FieldValue> =
            test_query.arguments.into_iter().map(|(k, v)| (Arc::from(k), v)).collect();

        let indexed_query: IndexedQuery = test_query.ir_query.try_into().unwrap();
        let constructed_test_item = InterpretedQuery::from_query_and_arguments(
            Arc::from(indexed_query),
            Arc::from(arguments),
        );

        let check_parsed: Result<_, QueryArgumentsError> = Err(ron::from_str(&check_data).unwrap());

        assert_eq!(check_parsed, constructed_test_item);
    }

    mod batching_fuzzer_repro_cases {
        use std::{cell::RefCell, collections::VecDeque, marker::PhantomData, sync::Arc};

        use crate::{
            interpreter::{
                Adapter, AsVertex, ContextIterator, ContextOutcomeIterator, ResolveEdgeInfo,
                ResolveInfo, VertexIterator, execution::interpret_ir,
            },
            ir::{EdgeParameters, FieldValue, IndexedQuery},
            numbers_interpreter::NumbersAdapter,
            test_types::{TestIRQuery, TestInterpreterOutputData},
        };

        struct VariableChunkIterator<I: Iterator> {
            iter: I,
            buffer: VecDeque<I::Item>,
            chunk_sequence: u64,
            offset: usize,
        }

        impl<I: Iterator> VariableChunkIterator<I> {
            fn new(iter: I, chunk_sequence: u64) -> Self {
                let mut value =
                    Self { iter, buffer: VecDeque::with_capacity(4), chunk_sequence, offset: 0 };

                // Eagerly advancing the input iterator is important because that's how we repro:
                // https://github.com/obi1kenobi/trustfall/issues/205
                let chunk_size = value.next_chunk_size();
                value.buffer.extend(value.iter.by_ref().take(chunk_size));
                value
            }

            fn next_chunk_size(&mut self) -> usize {
                let next_chunk = ((self.chunk_sequence >> self.offset) & 3) + 1;
                if self.offset >= 62 {
                    self.offset = 0;
                } else {
                    self.offset += 2;
                }
                assert!(next_chunk >= 1);
                next_chunk as usize
            }
        }

        impl<I: Iterator> Iterator for VariableChunkIterator<I> {
            type Item = I::Item;

            fn next(&mut self) -> Option<Self::Item> {
                if let Some(element) = self.buffer.pop_front() {
                    Some(element)
                } else {
                    let next = self.iter.next();
                    if next.is_some() {
                        let elements_to_buffer = self.next_chunk_size() - 1;
                        self.buffer.extend(self.iter.by_ref().take(elements_to_buffer));
                    }
                    next
                }
            }
        }

        struct VariableBatchingAdapter<'a, AdapterT: Adapter<'a> + 'a> {
            adapter: AdapterT,
            batch_sequences: RefCell<VecDeque<u64>>,
            _marker: PhantomData<&'a ()>,
        }

        impl<'a, AdapterT: Adapter<'a> + 'a> VariableBatchingAdapter<'a, AdapterT> {
            fn new(adapter: AdapterT, batch_sequences: VecDeque<u64>) -> Self {
                Self {
                    adapter,
                    batch_sequences: RefCell::new(batch_sequences),
                    _marker: PhantomData,
                }
            }
        }

        impl<'a, AdapterT: Adapter<'a> + 'a> Adapter<'a> for VariableBatchingAdapter<'a, AdapterT> {
            type Vertex = AdapterT::Vertex;

            fn resolve_starting_vertices(
                &self,
                edge_name: &Arc<str>,
                parameters: &EdgeParameters,
                resolve_info: &ResolveInfo,
            ) -> VertexIterator<'a, Self::Vertex> {
                let mut batch_sequences_ref = self.batch_sequences.borrow_mut();
                let sequence = batch_sequences_ref.pop_front().unwrap_or(0);
                drop(batch_sequences_ref);

                let inner =
                    self.adapter.resolve_starting_vertices(edge_name, parameters, resolve_info);
                Box::new(VariableChunkIterator::new(inner, sequence))
            }

            fn resolve_property<V: AsVertex<Self::Vertex> + 'a>(
                &self,
                contexts: ContextIterator<'a, V>,
                type_name: &Arc<str>,
                property_name: &Arc<str>,
                resolve_info: &ResolveInfo,
            ) -> ContextOutcomeIterator<'a, V, FieldValue> {
                let mut batch_sequences_ref = self.batch_sequences.borrow_mut();
                let sequence = batch_sequences_ref.pop_front().unwrap_or(0);
                drop(batch_sequences_ref);

                let inner = self.adapter.resolve_property(
                    Box::new(contexts),
                    type_name,
                    property_name,
                    resolve_info,
                );
                Box::new(VariableChunkIterator::new(inner, sequence))
            }

            fn resolve_neighbors<V: AsVertex<Self::Vertex> + 'a>(
                &self,
                contexts: ContextIterator<'a, V>,
                type_name: &Arc<str>,
                edge_name: &Arc<str>,
                parameters: &EdgeParameters,
                resolve_info: &ResolveEdgeInfo,
            ) -> ContextOutcomeIterator<'a, V, VertexIterator<'a, Self::Vertex>> {
                let mut batch_sequences_ref = self.batch_sequences.borrow_mut();
                let sequence = batch_sequences_ref.pop_front().unwrap_or(0);
                drop(batch_sequences_ref);

                let inner = self.adapter.resolve_neighbors(
                    contexts,
                    type_name,
                    edge_name,
                    parameters,
                    resolve_info,
                );
                Box::new(VariableChunkIterator::new(inner, sequence))
            }

            fn resolve_coercion<V: AsVertex<Self::Vertex> + 'a>(
                &self,
                contexts: ContextIterator<'a, V>,
                type_name: &Arc<str>,
                coerce_to_type: &Arc<str>,
                resolve_info: &ResolveInfo,
            ) -> ContextOutcomeIterator<'a, V, bool> {
                let mut batch_sequences_ref = self.batch_sequences.borrow_mut();
                let sequence = batch_sequences_ref.pop_front().unwrap_or(0);
                drop(batch_sequences_ref);

                let inner = self.adapter.resolve_coercion(
                    contexts,
                    type_name,
                    coerce_to_type,
                    resolve_info,
                );
                Box::new(VariableChunkIterator::new(inner, sequence))
            }
        }

        fn run_test(file_stub: &str, batch_sequences: Vec<u64>) {
            let contents = std::fs::read_to_string(format!(
                "test_data/tests/valid_queries/{file_stub}.ir.ron"
            ))
            .expect("failed to read file");
            let input_data: TestIRQuery = ron::from_str::<Result<TestIRQuery, ()>>(&contents)
                .expect("failed to parse file")
                .expect("Err result");

            let output_contents = std::fs::read_to_string(format!(
                "test_data/tests/valid_queries/{file_stub}.output.ron"
            ))
            .expect("failed to read file");
            let output_data: TestInterpreterOutputData =
                ron::from_str(&output_contents).expect("failed to parse file");

            let batch_sequences: VecDeque<u64> = batch_sequences.into_iter().collect();

            let indexed_query: Arc<IndexedQuery> =
                Arc::new(input_data.ir_query.try_into().unwrap());
            assert_eq!(&output_data.outputs, &indexed_query.outputs);

            let arguments =
                Arc::new(input_data.arguments.into_iter().map(|(k, v)| (k.into(), v)).collect());

            #[allow(clippy::arc_with_non_send_sync)]
            let adapter =
                Arc::new(VariableBatchingAdapter::new(NumbersAdapter::new(), batch_sequences));
            let actual_results: Vec<_> =
                interpret_ir(adapter, indexed_query, arguments).unwrap().collect();

            assert_eq!(output_data.results, actual_results);
        }

        /// Reentrancy crash when `@output` resolution eagerly pulls
        /// multiple upstream contexts which subsequently need to enter and resolve a `@fold`:
        /// https://github.com/obi1kenobi/trustfall/issues/205
        #[test]
        fn repro_issue_205() {
            let input_file = "outputs_both_inside_and_outside_fold";
            let batch_sequences = vec![0, 0, u64::MAX];

            run_test(input_file, batch_sequences);
        }
    }
}
