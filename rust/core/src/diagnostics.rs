//! Host diagnostics with an optional sink scoped to the calling thread.

use std::{cell::RefCell, fmt, io::{self, Write}, rc::Rc};

type Sink = Rc<dyn Fn(bool, &str)>;

thread_local! {
    static SINK: RefCell<Option<Sink>> = const { RefCell::new(None) };
}

struct RestoreSink(Option<Sink>);

impl Drop for RestoreSink {
    fn drop(&mut self) {
        drop(SINK.with(|slot| slot.replace(self.0.take())));
    }
}

/// Install a sink for `run` on this thread. A nested scope temporarily replaces
/// its outer sink, which is restored on return or unwind. Other threads do not
/// inherit the sink. The callback runs synchronously and must avoid panicking
/// or recursively writing diagnostics.
pub fn with_sink<R>(sink: impl Fn(bool, &str) + 'static, run: impl FnOnce() -> R) -> R {
    let sink: Sink = Rc::new(sink);
    let _restore = RestoreSink(SINK.with(|slot| slot.replace(Some(sink))));
    run()
}

/// Print a line to stderr (`error == true`) or stdout, and forward the entire
/// message to the current thread's sink without the added trailing newline.
pub fn write(error: bool, args: fmt::Arguments<'_>) {
    let sink = SINK.try_with(|slot| slot.borrow().clone()).ok().flatten();
    if let Some(sink) = sink {
        let owned;
        let message = if let Some(text) = args.as_str() {
            text
        } else {
            owned = args.to_string();
            &owned
        };
        sink(error, message);
        // A detached Windows GUI has no console. A redirected pipe can also
        // close while a firmware callback is running; neither should panic.
        if error {
            let _ = writeln!(io::stderr().lock(), "{message}");
        } else {
            let _ = writeln!(io::stdout().lock(), "{message}");
        }
    } else if error {
        std::eprintln!("{args}");
    } else {
        std::println!("{args}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::thread;

    type Recorded = Rc<RefCell<Vec<(bool, String)>>>;

    fn record() -> (Recorded, impl Fn(bool, &str) + 'static) {
        let messages = Rc::new(RefCell::new(Vec::new()));
        let target = messages.clone();
        (messages, move |error: bool, message: &str| {
            target.borrow_mut().push((error, message.to_owned()));
        })
    }

    #[test]
    fn restores_nested_sinks_on_return_and_unwind() {
        let (outer, outer_sink) = record();
        let (inner, inner_sink) = record();
        let (unwound, unwound_sink) = record();
        let result = with_sink(outer_sink, || {
            println!("outer {}\nsecond line", 1);
            with_sink(inner_sink, || eprintln!("inner"));
            assert!(catch_unwind(AssertUnwindSafe(|| {
                with_sink(unwound_sink, || {
                    eprintln!();
                    panic!("test unwind");
                });
            }))
            .is_err());
            write(true, format_args!("outer 2"));
            42
        });
        println!("outside");
        assert_eq!(result, 42);
        assert_eq!(
            *outer.borrow(),
            [
                (false, "outer 1\nsecond line".to_owned()),
                (true, "outer 2".to_owned()),
            ]
        );
        assert_eq!(*inner.borrow(), [(true, "inner".to_owned())]);
        assert_eq!(*unwound.borrow(), [(true, String::new())]);
    }

    #[test]
    fn sinks_are_not_inherited_by_other_threads() {
        let (parent, parent_sink) = record();
        with_sink(parent_sink, || {
            thread::spawn(|| {
                println!("outside on child");
                let (child, child_sink) = record();
                with_sink(child_sink, || eprintln!("child"));
                assert_eq!(*child.borrow(), [(true, "child".to_owned())]);
            })
            .join()
            .unwrap();
            println!("parent");
        });
        assert_eq!(*parent.borrow(), [(false, "parent".to_owned())]);
    }
}
