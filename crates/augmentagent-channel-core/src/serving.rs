//! Which provider and model served a piece of work (#667).
//!
//! A failover is quiet, so stored output has to say who wrote it. Each adapter
//! calls [`note`] with the model it really asked. A caller that wants to know
//! wraps its work in [`observe`] and gets the last one noted: a provider that
//! failed is replaced by the one that answered after it.
use std::cell::RefCell;
use std::future::Future;

use crate::providers::ProviderKind;

tokio::task_local! {
    static SERVED: RefCell<Option<String>>;
}

/// Run `work` and report the last `provider/model` asked in it, if any. Calls
/// made on another task are not seen.
pub async fn observe<F: Future>(work: F) -> (F::Output, Option<String>) {
    SERVED
        .scope(RefCell::new(None), async {
            let output = work.await;
            (output, SERVED.with(|served| served.borrow_mut().take()))
        })
        .await
}

/// `provider` is being asked with `model`. Outside [`observe`] it does nothing.
pub fn note(provider: ProviderKind, model: &str) {
    let _ = SERVED.try_with(|served| *served.borrow_mut() = Some(format!("{}/{model}", provider.name())));
}
