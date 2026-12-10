# Rust Adapters

An adapter is how Trustfall reads a data source. It answers four kinds of question: which
vertices a query starts from, what the value of a vertex's property is, which vertices are across
an edge from a vertex, and whether a vertex is of a more specific type.

Which trait to implement depends on two things about the data source.

| The data source | cannot fail | can fail |
| --- | --- | --- |
| is read directly | `BasicAdapter` or `Adapter` | `FallibleAdapter` |

Choose by what the data source is, not by what might be convenient later. An adapter over data
that is already in memory has no errors to report, and `BasicAdapter` lets it be written without
any `Result` or `Ok`. Every `Adapter` can also be used wherever a `FallibleAdapter` is expected.

## Adapters that cannot fail

Start with [`BasicAdapter`](https://docs.rs/trustfall/latest/trustfall/provider/trait.BasicAdapter.html).
Its documentation and the
[examples](https://github.com/obi1kenobi/trustfall/tree/main/trustfall/examples) cover it.
Implement [`Adapter`](https://docs.rs/trustfall/latest/trustfall/provider/trait.Adapter.html)
instead when the adapter should use what Trustfall knows about the query to fetch less data.

Run a query with `execute_query`, which returns an iterator of results.

## Adapters that can fail

An adapter whose data source can fail while a query is running, such as one behind a network,
implements `FallibleAdapter`. It differs from `Adapter` in one way: each resolver reports
a failure in place of the item it could not produce.

- A starting vertex or a neighbor that could not be produced is an `Err` among the vertices.
- A property value or a type check that could not be resolved is an `Err` as the outcome of its
  context. The context itself is returned as usual.
- An edge that could not be looked up at all has one neighbor, which is the `Err`.

The error type is the adapter's choice. It does not have to be `Send`, `Sync`, or implement
`std::error::Error`, so `anyhow::Error` and `Box<dyn Error>` both work.

The `try_resolve_property_with`, `try_resolve_neighbors_with` and `try_resolve_coercion_with`
helpers take a function that returns a `Result` and do the rest:

```rust
fn resolve_property<V: AsVertex<Self::Vertex> + 'a>(
    &self,
    contexts: ContextIterator<'a, V>,
    type_name: &Arc<str>,
    property_name: &Arc<str>,
    _resolve_info: &ResolveInfo,
) -> ContextOutcomeIterator<'a, V, Result<FieldValue, Self::Error>> {
    match (type_name.as_ref(), property_name.as_ref()) {
        ("User", "karma") => try_resolve_property_with(contexts, |user: &User| {
            let profile = self.client.fetch_profile(&user.id)?;
            Ok(profile.karma.into())
        }),
        _ => unreachable!(),
    }
}
```

### What a failure does to a query

Run a query with `try_execute_query`. Each item it produces is either a result of the query
or an error that the adapter reported.

```rust
for result in try_execute_query(&schema, adapter, query, variables)? {
    match result {
        Ok(row) => println!("{row:?}"),
        Err(error) => eprintln!("a result is missing: {error}"),
    }
}
```

An error takes the place of the results that needed the item the adapter could not produce.
The other results are the ones the query would have had if nothing had failed, in the same
order. Nothing more is asked of the adapter on behalf of a result that has already failed.

An error inside a `@fold` takes the place of the whole result that the fold belongs to.
Leaving the element out would produce a list that looks complete and is not.

What to do about an error is up to the code running the query. To stop at the first one,
stop iterating, for instance with `?` on each item. To skip errors, ignore them and continue.
Because results are produced lazily, an error that comes after the results a caller takes is
never run into.
