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

use std::{
    cell::RefCell,
    collections::VecDeque,
    pin::Pin,
    rc::Rc,
    task::{Context, Poll},
};

use futures_core::{Stream, ready};

use super::erasure::Expansion;

struct Bypass<Rows, T, E> {
    rows: Rows,
    /// Whether `rows` has ended. It is not polled again once it has.
    ended: bool,
    /// A context taken from `rows` that the resolver has yet to pull.
    next_context: Option<T>,
    /// The number of contexts the resolver has pulled.
    pulled: usize,
    /// The failed rows that are yet to be rejoined, each with the value of `pulled`
    /// when it was reached: the number of contexts ahead of it.
    failed: VecDeque<(usize, E)>,
}

impl<T, E, Rows: Stream<Item = Result<T, E>> + Unpin> Bypass<Rows, T, E> {
    fn poll_row(&mut self, cx: &mut Context<'_>) -> Poll<Option<Result<T, E>>> {
        if self.ended {
            return Poll::Ready(None);
        }
        let row = ready!(Pin::new(&mut self.rows).poll_next(cx));
        self.ended = row.is_none();
        Poll::Ready(row)
    }
}

/// The contexts of the rows that have not failed, for a resolver to pull.
pub(super) struct Healthy<Rows, T, E>(Rc<RefCell<Bypass<Rows, T, E>>>);

impl<T, E, Rows: Stream<Item = Result<T, E>> + Unpin> Stream for Healthy<Rows, T, E> {
    type Item = T;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<T>> {
        let mut bypass = self.0.borrow_mut();
        let mut context = bypass.next_context.take();
        while context.is_none() {
            match ready!(bypass.poll_row(cx)) {
                None => return Poll::Ready(None),
                Some(Ok(row)) => context = Some(row),
                Some(Err(error)) => {
                    let contexts_ahead = bypass.pulled;
                    bypass.failed.push_back((contexts_ahead, error));
                }
            }
        }
        bypass.pulled += 1;
        Poll::Ready(context)
    }
}

/// A resolver's outcomes, with the failed rows back in their places.
pub(super) struct Rejoined<Rows, T, E, Outcomes> {
    bypass: Rc<RefCell<Bypass<Rows, T, E>>>,
    outcomes: Outcomes,
    /// The number of outcomes produced.
    produced: usize,
}

// No field is pinned in place, so this may move whatever the type of the outcomes is.
impl<Rows, T, E, Outcomes: Unpin> Unpin for Rejoined<Rows, T, E, Outcomes> {}

impl<T, E, Rows, Outcomes> Stream for Rejoined<Rows, T, E, Outcomes>
where
    Rows: Stream<Item = Result<T, E>> + Unpin,
    Outcomes: Stream + Unpin,
{
    type Item = Result<Outcomes::Item, E>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = &mut *self;
        let mut bypass = this.bypass.borrow_mut();

        // A failed row that the resolver has pulled past is next
        // once the outcomes of the contexts ahead of it have been produced.
        if let Some((contexts_ahead, _)) = bypass.failed.front()
            && *contexts_ahead <= this.produced
        {
            return Poll::Ready(bypass.failed.pop_front().map(|(_, error)| Err(error)));
        }

        // With no context left to resolve, the resolver would pull the next row. If that row
        // has failed, it is next, and nothing more is asked of the adapter in order to say so:
        // the resolver might otherwise pull any number of rows in search of a context.
        if this.produced == bypass.pulled && bypass.next_context.is_none() {
            match ready!(bypass.poll_row(cx)) {
                Some(Err(error)) => return Poll::Ready(Some(Err(error))),
                Some(Ok(context)) => bypass.next_context = Some(context),
                None => {}
            }
        }

        // The resolver pulls contexts through `Healthy` while it is polled,
        // so the bypass must not be borrowed then.
        drop(bypass);
        let outcome = ready!(Pin::new(&mut this.outcomes).poll_next(cx));
        let bypass = this.bypass.borrow();

        if outcome.is_some() {
            assert!(
                this.produced < bypass.pulled,
                "a resolver produced more outcomes than the contexts it was given",
            );
            this.produced += 1;
        } else {
            let resolved_every_context =
                bypass.next_context.is_none() && this.produced == bypass.pulled;
            assert!(
                resolved_every_context,
                "a resolver produced fewer outcomes than the contexts it was given",
            );
        }
        Poll::Ready(outcome.map(Ok))
    }
}

/// Runs `resolve` on the contexts of the `rows` that have not failed.
pub(super) fn bypass<T, E, Rows, Outcomes>(
    rows: Rows,
    resolve: impl FnOnce(Healthy<Rows, T, E>) -> Outcomes,
) -> Rejoined<Rows, T, E, Outcomes>
where
    Rows: Stream<Item = Result<T, E>> + Unpin,
    Outcomes: Stream + Unpin,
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

// No field is pinned in place, so this may move whatever the types of `f` and the expansion are.
impl<Rows: Unpin, Neighbors: Unpin, F, X, E> Unpin for Expanded<Rows, Neighbors, F, X, E> {}

impl<T, E, X, Rows, Neighbors, F> Stream for Expanded<Rows, Neighbors, F, X, E>
where
    X: Expansion,
    Rows: Stream<Item = Result<(T, Neighbors), E>> + Unpin,
    Neighbors: Stream<Item = Result<X::Neighbor, E>> + Unpin,
    F: FnMut(T) -> X,
{
    type Item = Result<X::Row, E>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if let Some(error) = this.failed_neighbor.take() {
            return Poll::Ready(Some(Err(error)));
        }
        loop {
            if let Some((expansion, neighbors)) = &mut this.current {
                match ready!(Pin::new(neighbors).poll_next(cx)) {
                    Some(Ok(neighbor)) => {
                        return Poll::Ready(Some(Ok(expansion.neighbor(neighbor))));
                    }
                    Some(Err(error)) => {
                        let Some(row) = expansion.failed_neighbor() else {
                            return Poll::Ready(Some(Err(error)));
                        };
                        this.failed_neighbor = Some(error);
                        return Poll::Ready(Some(Ok(row)));
                    }
                    None => {
                        let row = expansion.end();
                        this.current = None;
                        if let Some(row) = row {
                            return Poll::Ready(Some(Ok(row)));
                        }
                    }
                }
            }
            match ready!(Pin::new(&mut this.rows).poll_next(cx)) {
                Some(Ok((row, neighbors))) => this.current = Some(((this.f)(row), neighbors)),
                Some(Err(error)) => return Poll::Ready(Some(Err(error))),
                None => return Poll::Ready(None),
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
    std::iter::once(first).chain(second)
}

#[cfg(test)]
pub(super) mod tests {
    use std::{
        cell::Cell,
        future::{self, Future},
        mem,
        pin::{Pin, pin},
        rc::Rc,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        task::{Context, Poll, Wake, Waker},
    };

    use futures_core::Stream;
    use futures_util::{StreamExt, stream};

    use crate::interpreter::{
        bypass::{bypass, expand},
        erasure::Expansion,
    };

    /// Suspends the given number of times before completing.
    pub(in crate::interpreter) struct Suspend(pub(in crate::interpreter) u64);

    impl Future for Suspend {
        type Output = ();

        fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
            if self.0 == 0 {
                return Poll::Ready(());
            }
            self.0 -= 1;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    }

    /// Polls the stream to its end, as an executor would: again only once it has been woken.
    /// A stream that suspends without arranging that would never finish, and panics here instead.
    pub(in crate::interpreter) fn collect<T>(stream: impl Stream<Item = T>) -> Vec<T> {
        struct Woken(AtomicBool);

        impl Wake for Woken {
            fn wake(self: Arc<Self>) {
                self.0.store(true, Ordering::Relaxed);
            }
        }

        let woken = Arc::new(Woken(AtomicBool::new(false)));
        let waker = Waker::from(woken.clone());
        let mut stream = pin!(stream);
        let mut items = vec![];
        loop {
            woken.0.store(false, Ordering::Relaxed);
            match stream.as_mut().poll_next(&mut Context::from_waker(&waker)) {
                Poll::Ready(Some(item)) => items.push(item),
                Poll::Ready(None) => return items,
                Poll::Pending => assert!(
                    woken.0.load(Ordering::Relaxed),
                    "the stream suspended without arranging to be woken",
                ),
            }
        }
    }

    /// The rows that come out of a resolver working on `concurrency` contexts at once,
    /// where the contexts with smaller numbers take longer to resolve.
    fn rejoined(rows: Vec<Result<u64, u64>>, concurrency: usize) -> Vec<Result<u64, u64>> {
        collect(bypass(stream::iter(rows), |contexts| {
            contexts
                .map(|context| async move {
                    Suspend(8 - context).await;
                    context
                })
                .buffered(concurrency)
        }))
    }

    #[test]
    fn rows_keep_their_places_however_the_resolver_schedules_its_work() {
        // Every arrangement of up to six rows, each one failed or not.
        for len in 0..=6 {
            for failed in 0..1u64 << len {
                let rows: Vec<_> =
                    (0..len).map(|i| if failed >> i & 1 == 1 { Err(i) } else { Ok(i) }).collect();

                // A resolver that works on `n` contexts at once has pulled `n - 1` contexts
                // past the one whose outcome is next, along with any failed rows among them.
                for concurrency in 1..=rows.len() + 1 {
                    assert_eq!(rejoined(rows.clone(), concurrency), rows);
                }
            }
        }
    }

    #[test]
    fn failed_row_does_not_wait_for_the_outcomes_behind_it() {
        // The resolver finds the failed row while looking for a second context to work on.
        let rows = stream::iter([Ok(1), Err("failed"), Ok(2)]);
        let mut rejoined = bypass(rows, |contexts| {
            contexts
                .map(|context| async move {
                    if context == 2 {
                        future::pending::<()>().await;
                    }
                    context
                })
                .buffered(2)
        });

        let cx = &mut Context::from_waker(Waker::noop());
        assert_eq!(rejoined.poll_next_unpin(cx), Poll::Ready(Some(Ok(1))));
        assert_eq!(rejoined.poll_next_unpin(cx), Poll::Ready(Some(Err("failed"))));
        assert_eq!(rejoined.poll_next_unpin(cx), Poll::Pending);
    }

    #[test]
    fn failed_rows_are_rejoined_without_pulling_the_rows_after_them() {
        let pulled = Rc::new(Cell::new(0));
        let rows = stream::iter([Err("first"), Err("second"), Ok(1)]).inspect({
            let pulled = pulled.clone();
            move |_| pulled.set(pulled.get() + 1)
        });
        let mut rejoined = bypass(rows, |contexts| contexts);

        let cx = &mut Context::from_waker(Waker::noop());
        assert_eq!(rejoined.poll_next_unpin(cx), Poll::Ready(Some(Err("first"))));
        assert_eq!(pulled.get(), 1);
    }

    /// The outcomes of a resolver that breaks its contract, given two contexts.
    fn outcomes_of<Outcomes: Stream<Item = u8> + Unpin>(
        resolve: impl FnOnce(stream::LocalBoxStream<'static, u8>) -> Outcomes,
    ) -> Vec<Result<u8, &'static str>> {
        collect(bypass(stream::iter([Ok(1), Ok(2)]), |contexts| resolve(contexts.boxed_local())))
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
        outcomes_of(|contexts| contexts.chain(stream::iter([3])));
    }

    /// A stream of the `items` that suspends ahead of each.
    fn suspending<T: 'static>(
        items: impl IntoIterator<Item = T, IntoIter: 'static>,
    ) -> stream::LocalBoxStream<'static, T> {
        stream::iter(items)
            .then(|item| async move {
                Suspend(1).await;
                item
            })
            .boxed_local()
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
                let rows_and_neighbors = rows
                    .clone()
                    .into_iter()
                    .map(|row| row.map(|(row, neighbors)| (row, suspending(neighbors))));
                let expanded = collect(expand(suspending(rows_and_neighbors), |row| Pairs {
                    row,
                    failed: false,
                }));
                assert_eq!(expanded, expected(&rows), "{rows:?}");
            }
        }
    }
}
