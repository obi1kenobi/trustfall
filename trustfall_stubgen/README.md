# trustfall_stubgen

Given a Trustfall schema, autogenerate a high-quality Rust adapter stub
fully wired up with all types, properties, and edges referenced in the schema.

First, install the CLI with: `cargo install --locked trustfall_stubgen`
Then generate Trustfall adapter stubs for your schema with:
```
trustfall_stubgen --schema <your_schema.graphql> --target <output_directory>
```
Under the hood this directly calls the [`generate_rust_stub()`](https://docs.rs/trustfall_stubgen/latest/trustfall_stubgen/fn.generate_rust_stub.html) function from this crate.
This crate can also be used as a library, so you can call that function directly from
your own code without going through the CLI.

The generated Trustfall adapter stub has the following structure:
| file name              | purpose                                                |
| ---------------------- | ------------------------------------------------------ |
| adapter/mod.rs         | connects everything together                           |
| adapter/schema.graphql | contains the schema for the adapter                    |
| adapter/adapter.rs     | contains the adapter implementation                    |
| adapter/vertex.rs      | contains the vertex type definition                    |
| adapter/entrypoints.rs | contains the entry points where all queries must start |
| adapter/properties.rs  | contains the property implementations                  |
| adapter/edges.rs       | contains the edge implementations                      |
| adapter/tests.rs       | contains test code                                     |

## Example

Create a new library crate that depends on Trustfall:
```
cargo new --lib book_adapter
cd book_adapter
cargo add trustfall
```

Save the following schema as `schema.graphql` in the new `book_adapter` directory.
The directives are the same in every Trustfall schema:
```graphql
schema {
    query: RootSchemaQuery
}
directive @filter(
    op: String!
    value: [String!]
) repeatable on FIELD | INLINE_FRAGMENT
directive @tag(
    name: String
) repeatable on FIELD
directive @output(
    name: String
) repeatable on FIELD
directive @optional on FIELD
directive @recurse(
    depth: Int!
) on FIELD
directive @fold on FIELD
directive @transform(
    op: String!
) repeatable on FIELD

type RootSchemaQuery {
    Book(title: String!): Book
    Author: [Author!]!
}

type Author {
    name: String!

    wrote: [Book!]
}

type Book {
    title: String!
    publicationYear: Int

    writtenBy: [Author!]!
}
```

Generate the adapter stub, then add it to the crate and check that it compiles:
```
trustfall_stubgen --schema schema.graphql --target src
echo "mod adapter;" >> src/lib.rs
cargo check
```

The stub is now in `src/adapter`. Everything you need to fill in is marked with a `todo!()`.
The compiler will warn about unused code until you do.

The example's files are also available separately:
[the schema](https://github.com/obi1kenobi/trustfall/blob/main/trustfall_stubgen/test_data/readme_example.graphql)
and [the generated adapter stub](https://github.com/obi1kenobi/trustfall/tree/main/trustfall_stubgen/test_data/expected_outputs/readme_example/adapter).

See a larger example of
[a generated adapter stub](https://github.com/obi1kenobi/trustfall/tree/main/trustfall_stubgen/test_data/expected_outputs/hackernews/adapter)
from this crate's test suite.
