//! Takes the rows of a stage that have failed around the parts of the interpreter
//! that only work on the others: resolvers, and the [`Expansion`] of a row into rows.
//!
//! A resolver takes contexts and returns an outcome for each, in the same order.
//! A failed row has no context to give it, yet must leave the resolver's stage
//! in the same place among the other rows as it entered.
//!
//! The rows are therefore split as the resolver pulls them. [`Healthy`] gives it the contexts,
//! noting where the failed rows were, and [`Rejoined`] puts those back between its outcomes.
//! Since a resolver may pull many contexts before it returns any outcome, the place of
//! a failed row is recorded as a count of contexts rather than taken from the order of events.
//!
//! An expansion is given one row or neighbor at a time, so a failed one simply takes the place
//! of the rows it would have been expanded into: see [`Expanded`].

use std::{cell::RefCell, collections::VecDeque, iter, rc::Rc};

use super::erasure::Expansion;

struct Bypass<Rows, T, E> {
    rows: Rows,
    /// Whether `rows` has ended. It is not pulled from again once it has.
    ended: bool,
    /// A context taken from `rows` that the resolver has yet to pull.
    next_context: Option<T>,
    /// The number of contexts the resolver has pulled.
    pulled: usize,
    /// The failed rows that are yet to be rejoined, each with the value of `pulled`
    /// when it was reached: the number of contexts ahead of it.
    failed: VecDeque<(usize, E)>,
}

impl<T, E, Rows: Iterator<Item = Result<T, E>>> Bypass<Rows, T, E> {
    fn next_row(&mut self) -> Option<Result<T, E>> {
        if self.ended {
            return None;
        }
        let row = self.rows.next();
        self.ended = row.is_none();
        row
    }
}

/// The contexts of the rows that have not failed, for a resolver to pull.
pub(super) struct Healthy<Rows, T, E>(Rc<RefCell<Bypass<Rows, T, E>>>);

impl<T, E, Rows: Iterator<Item = Result<T, E>>> Iterator for Healthy<Rows, T, E> {
    type Item = T;

    fn next(&mut self) -> Option<T> {
        let mut bypass = self.0.borrow_mut();
        let mut context = bypass.next_context.take();
        while context.is_none() {
            match bypass.next_row()? {
                Ok(row) => context = Some(row),
                Err(error) => {
                    let contexts_ahead = bypass.pulled;
                    bypass.failed.push_back((contexts_ahead, error));
                }
            }
        }
        bypass.pulled += 1;
        context
    }
}

/// A resolver's outcomes, with the failed rows back in their places.
pub(super) struct Rejoined<Rows, T, E, Outcomes> {
    bypass: Rc<RefCell<Bypass<Rows, T, E>>>,
    outcomes: Outcomes,
    /// The number of outcomes produced.
    produced: usize,
}

impl<T, E, Rows, Outcomes> Iterator for Rejoined<Rows, T, E, Outcomes>
where
    Rows: Iterator<Item = Result<T, E>>,
    Outcomes: Iterator,
{
    type Item = Result<Outcomes::Item, E>;

    fn next(&mut self) -> Option<Self::Item> {
        let mut bypass = self.bypass.borrow_mut();

        // A failed row that the resolver has pulled past is next
        // once the outcomes of the contexts ahead of it have been produced.
        if let Some((contexts_ahead, _)) = bypass.failed.front()
            && *contexts_ahead <= self.produced
        {
            return bypass.failed.pop_front().map(|(_, error)| Err(error));
        }

        // With no context left to resolve, the resolver would pull the next row. If that row
        // has failed, it is next, and nothing more is asked of the adapter in order to say so:
        // the resolver might otherwise pull any number of rows in search of a context.
        if self.produced == bypass.pulled && bypass.next_context.is_none() {
            match bypass.next_row() {
                Some(Err(error)) => return Some(Err(error)),
                Some(Ok(context)) => bypass.next_context = Some(context),
                None => {}
            }
        }

        // The resolver pulls contexts through `Healthy` while it runs,
        // so the bypass must not be borrowed then.
        drop(bypass);
        let outcome = self.outcomes.next();
        let bypass = self.bypass.borrow();

        if outcome.is_some() {
            assert!(
                self.produced < bypass.pulled,
                "a resolver produced more outcomes than the contexts it was given",
            );
            self.produced += 1;
        } else {
            let resolved_every_context =
                bypass.next_context.is_none() && self.produced == bypass.pulled;
            assert!(
                resolved_every_context,
                "a resolver produced fewer outcomes than the contexts it was given",
            );
        }
        outcome.map(Ok)
    }
}

/// Runs `resolve` on the contexts of the `rows` that have not failed.
pub(super) fn bypass<T, E, Rows, Outcomes>(
    rows: Rows,
    resolve: impl FnOnce(Healthy<Rows, T, E>) -> Outcomes,
) -> Rejoined<Rows, T, E, Outcomes>
where
    Rows: Iterator<Item = Result<T, E>>,
    Outcomes: Iterator,
{
    let bypass = Rc::new(RefCell::new(Bypass {
        rows,
        ended: false,
        next_context: None,
        pulled: 0,
        failed: VecDeque::new(),
    }));
    let outcomes = resolve(Healthy(bypass.clone()));
    Rejoined { bypass, outcomes, produced: 0 }
}

/// The rows of the [`Expansion`]s of the rows that have not failed, with the failed rows
/// in their places. A failed neighbor takes the place of the row it would have become,
/// after any row that the expansion produces ahead of it.
pub(super) struct Expanded<Rows, Neighbors, F, X, E> {
    rows: Rows,
    f: F,
    /// The expansion of the row being expanded, with the neighbors it has yet to be given.
    current: Option<(X, Neighbors)>,
    /// A failed neighbor that is next, the expansion having produced a row ahead of it.
    failed_neighbor: Option<E>,
}

impl<T, E, X, Rows, Neighbors, F> Iterator for Expanded<Rows, Neighbors, F, X, E>
where
    X: Expansion,
    Rows: Iterator<Item = Result<(T, Neighbors), E>>,
    Neighbors: Iterator<Item = Result<X::Neighbor, E>>,
    F: FnMut(T) -> X,
{
    type Item = Result<X::Row, E>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(error) = self.failed_neighbor.take() {
            return Some(Err(error));
        }
        loop {
            if let Some((expansion, neighbors)) = &mut self.current {
                match neighbors.next() {
                    Some(Ok(neighbor)) => return Some(Ok(expansion.neighbor(neighbor))),
                    Some(Err(error)) => {
                        let Some(row) = expansion.failed_neighbor() else {
                            return Some(Err(error));
                        };
                        self.failed_neighbor = Some(error);
                        return Some(Ok(row));
                    }
                    None => {
                        let row = expansion.end();
                        self.current = None;
                        if let Some(row) = row {
                            return Some(Ok(row));
                        }
                    }
                }
            }
            match self.rows.next()? {
                Ok((row, neighbors)) => self.current = Some(((self.f)(row), neighbors)),
                Err(error) => return Some(Err(error)),
            }
        }
    }
}

/// Expands each of the `rows` that has not failed with the expansion that `f` makes of it.
pub(super) fn expand<Rows, Neighbors, F, X, E>(
    rows: Rows,
    f: F,
) -> Expanded<Rows, Neighbors, F, X, E> {
    Expanded { rows, f, current: None, failed_neighbor: None }
}

/// What a property that could not be resolved means for its row: the row fails.
pub(super) fn property_row<Context, Value, E>(
    outcome: Result<(Context, Result<Value, E>), E>,
) -> Result<(Context, Value), E> {
    let (context, value) = outcome?;
    Ok((context, value?))
}

/// What a coercion that could not be resolved means for its row.
pub(super) fn coercion_rows<Context, E>(
    outcome: Result<(Context, Result<bool, E>), E>,
) -> impl Iterator<Item = Result<(Context, bool), E>> {
    let (first, second) = match outcome {
        Ok((context, Ok(can_coerce))) => (Ok((context, can_coerce)), None),
        // A vertex is only treated as the type it was to be coerced to once it is known
        // to be of that type, which this one is not. Whatever would be done with a vertex
        // that is not of that type is therefore done with it, and the error follows.
        //
        // This matters in `@recurse`, where such a vertex remains a result of the query,
        // one that just isn't recursed from. So do the vertices that led to it,
        // whose results are carried within its context until the recursion is over.
        Ok((context, Err(error))) => (Ok((context, false)), Some(Err(error))),
        Err(error) => (Err(error), None),
    };
    iter::once(first).chain(second)
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, collections::VecDeque, iter, mem, rc::Rc};

    use crate::interpreter::{
        bypass::{bypass, expand},
        erasure::Expansion,
    };

    /// The rows that come out of a resolver which, before it resolves a context,
    /// has pulled up to `ahead` of the contexts after it.
    fn rejoined(rows: Vec<Result<u64, u64>>, ahead: usize) -> Vec<Result<u64, u64>> {
        bypass(rows.into_iter(), |mut contexts| {
            let mut pulled = VecDeque::new();
            iter::from_fn(move || {
                while pulled.len() <= ahead
                    && let Some(context) = contexts.next()
                {
                    pulled.push_back(context);
                }
                pulled.pop_front()
            })
        })
        .collect()
    }

    #[test]
    fn rows_keep_their_places_however_far_ahead_the_resolver_pulls() {
        // Every arrangement of up to six rows, each one failed or not.
        for len in 0..=6 {
            for failed in 0..1u64 << len {
                let rows: Vec<_> =
                    (0..len).map(|i| if failed >> i & 1 == 1 { Err(i) } else { Ok(i) }).collect();

                for ahead in 0..=rows.len() {
                    assert_eq!(rejoined(rows.clone(), ahead), rows);
                }
            }
        }
    }

    #[test]
    fn failed_rows_are_rejoined_without_pulling_the_rows_after_them() {
        let pulled = Rc::new(Cell::new(0));
        let rows = [Err("first"), Err("second"), Ok(1)].into_iter().inspect({
            let pulled = pulled.clone();
            move |_| pulled.set(pulled.get() + 1)
        });
        let mut rejoined = bypass(rows, |contexts| contexts);

        assert_eq!(rejoined.next(), Some(Err("first")));
        assert_eq!(pulled.get(), 1);
    }

    /// The outcomes of a resolver that breaks its contract, given two contexts.
    fn outcomes_of<Outcomes: Iterator<Item = u8>>(
        resolve: impl FnOnce(Box<dyn Iterator<Item = u8>>) -> Outcomes,
    ) -> Vec<Result<u8, &'static str>> {
        bypass([Ok(1), Ok(2)].into_iter(), |contexts| resolve(Box::new(contexts))).collect()
    }

    #[test]
    #[should_panic(expected = "fewer outcomes")]
    fn resolver_that_stops_before_its_last_context_is_caught() {
        outcomes_of(|contexts| contexts.take(1));
    }

    #[test]
    #[should_panic(expected = "fewer outcomes")]
    fn resolver_that_pulls_a_context_and_drops_it_is_caught() {
        outcomes_of(|contexts| contexts.skip(1));
    }

    #[test]
    #[should_panic(expected = "more outcomes")]
    fn resolver_that_invents_an_outcome_is_caught() {
        outcomes_of(|contexts| contexts.chain([3]));
    }

    const AHEAD: u64 = 100;
    const END: u64 = 200;

    /// Expands a row into a row for each of its neighbors, then one at the end,
    /// with one more ahead of the first neighbor that failed.
    struct Pairs {
        row: u64,
        failed: bool,
    }

    impl Expansion for Pairs {
        type Neighbor = u64;
        type Row = (u64, u64);

        fn neighbor(&mut self, neighbor: u64) -> (u64, u64) {
            (self.row, neighbor)
        }

        fn failed_neighbor(&mut self) -> Option<(u64, u64)> {
            (!mem::replace(&mut self.failed, true)).then_some((self.row, AHEAD))
        }

        fn end(&mut self) -> Option<(u64, u64)> {
            Some((self.row, END))
        }
    }

    type Row = Result<(u64, Vec<Result<u64, u64>>), u64>;

    /// What expanding `rows` with [`Pairs`] produces, written out one row at a time.
    fn expected(rows: &[Row]) -> Vec<Result<(u64, u64), u64>> {
        let mut expected = vec![];
        for row in rows {
            let (row, neighbors) = match row {
                Ok(row) => row,
                Err(error) => {
                    expected.push(Err(*error));
                    continue;
                }
            };
            let mut failed = false;
            for neighbor in neighbors {
                match neighbor {
                    Ok(neighbor) => expected.push(Ok((*row, *neighbor))),
                    Err(error) => {
                        if !mem::replace(&mut failed, true) {
                            expected.push(Ok((*row, AHEAD)));
                        }
                        expected.push(Err(*error));
                    }
                }
            }
            expected.push(Ok((*row, END)));
        }
        expected
    }

    #[test]
    fn expanded_rows_keep_their_places() {
        // A row either failed, or has up to two neighbors, each of which failed or not.
        let shapes: [Option<&[bool]>; 8] = [
            None,
            Some(&[]),
            Some(&[false]),
            Some(&[true]),
            Some(&[false, false]),
            Some(&[false, true]),
            Some(&[true, false]),
            Some(&[true, true]),
        ];
        let row = |i: u64, shape: Option<&[bool]>| -> Row {
            let Some(neighbors) = shape else { return Err(10 * i) };
            let neighbors = neighbors.iter().zip(1..).map(|(&failed, j)| {
                let neighbor = 10 * i + j;
                if failed { Err(neighbor) } else { Ok(neighbor) }
            });
            Ok((i, neighbors.collect()))
        };

        // Every sequence of up to three rows of those shapes.
        for len in 0..=3 {
            for sequence in 0..shapes.len().pow(len) {
                let rows: Vec<Row> = (0..len)
                    .map(|i| row(i.into(), shapes[sequence / shapes.len().pow(i) % shapes.len()]))
                    .collect();
                let expanded: Vec<_> = expand(
                    rows.clone().into_iter().map(|row| row.map(|(row, ns)| (row, ns.into_iter()))),
                    |row| Pairs { row, failed: false },
                )
                .collect();
                assert_eq!(expanded, expected(&rows), "{rows:?}");
            }
        }
    }
}
