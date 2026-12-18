//! Serializes changes to one checkout and drains them during shutdown.

use std::marker::PhantomData;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use tokio::sync::{Mutex, OwnedMutexGuard};

#[derive(Clone, Default)]
pub struct CheckoutGate(Arc<Inner>);

#[derive(Default)]
struct Inner {
    operation: Arc<Mutex<()>>,
    closing: AtomicBool,
    waiting_acquires: AtomicUsize,
}

pub enum DocumentWrite {}
pub enum BatchWrite {}
pub enum RepositorySync {}

/// Keep this alive through the disk operation, any rollback, and publication of
/// the resulting checkout state. Blocking workers take ownership of the permit.
pub struct CheckoutPermit<Operation> {
    _guard: OwnedMutexGuard<()>,
    _operation: PhantomData<Operation>,
}

impl CheckoutGate {
    pub fn is_closing(&self) -> bool {
        self.0.closing.load(Ordering::Acquire)
    }

    pub fn begin_shutdown(&self) {
        self.0.closing.store(true, Ordering::Release);
    }

    pub async fn shutdown(&self) {
        self.begin_shutdown();
        let _drained = self.0.operation.lock().await;
    }

    pub async fn document_write(&self) -> Option<CheckoutPermit<DocumentWrite>> {
        self.acquire().await
    }

    pub async fn batch_write(&self) -> Option<CheckoutPermit<BatchWrite>> {
        self.acquire().await
    }

    pub(crate) async fn repository_sync(&self) -> Option<CheckoutPermit<RepositorySync>> {
        self.acquire().await
    }

    pub(crate) fn try_repository_sync(&self) -> Option<CheckoutPermit<RepositorySync>> {
        if self.is_closing() {
            return None;
        }
        let guard = Arc::clone(&self.0.operation).try_lock_owned().ok()?;
        self.admit(guard)
    }

    pub fn waiting_acquires(&self) -> usize {
        self.0.waiting_acquires.load(Ordering::Acquire)
    }

    async fn acquire<Operation>(&self) -> Option<CheckoutPermit<Operation>> {
        if self.is_closing() {
            return None;
        }
        struct WaiterGuard<'a>(&'a AtomicUsize);
        impl Drop for WaiterGuard<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::AcqRel);
            }
        }
        self.0.waiting_acquires.fetch_add(1, Ordering::AcqRel);
        let _waiter = WaiterGuard(&self.0.waiting_acquires);
        let guard = Arc::clone(&self.0.operation).lock_owned().await;
        self.admit(guard)
    }

    fn admit<Operation>(&self, guard: OwnedMutexGuard<()>) -> Option<CheckoutPermit<Operation>> {
        if self.is_closing() {
            return None;
        }
        Some(CheckoutPermit {
            _guard: guard,
            _operation: PhantomData,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn shutdown_rejects_queued_writes_and_drains_an_active_document_write() {
        let gate = CheckoutGate::default();
        let document = gate.document_write().await.unwrap();
        assert!(gate.try_repository_sync().is_none());
        let mut batch = std::pin::pin!(gate.batch_write());
        assert!(futures_util::poll!(&mut batch).is_pending());
        let mut shutdown = std::pin::pin!(gate.shutdown());
        assert!(futures_util::poll!(&mut shutdown).is_pending());
        assert!(gate.document_write().await.is_none());
        drop(document);
        assert!(batch.await.is_none());
        shutdown.await;
        assert!(gate.try_repository_sync().is_none());
    }
}
