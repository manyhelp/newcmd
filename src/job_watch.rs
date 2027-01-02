//! One blocking completion-port reader shared by all watched jobs.
//! Packets are wake-ups only. The live job, not packet order, decides state.
use std::collections::HashMap;
use std::io;
use std::mem::{offset_of, size_of, size_of_val};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::{from_mut, from_ref, null, null_mut, without_provenance_mut};
use std::sync::{Arc, Mutex, Weak};
use std::thread;
use windows_sys::Win32::Foundation::{ERROR_MORE_DATA, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::IO::{
    CreateIoCompletionPort, GetQueuedCompletionStatus, PostQueuedCompletionStatus,
};
use windows_sys::Win32::System::JobObjects::{
    JOBOBJECT_ASSOCIATE_COMPLETION_PORT, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
    JOBOBJECT_BASIC_PROCESS_ID_LIST, JobObjectAssociateCompletionPortInformation,
    JobObjectBasicAccountingInformation, JobObjectBasicProcessIdList, QueryInformationJobObject,
    SetInformationJobObject,
};
use windows_sys::Win32::System::SystemServices::{
    JOB_OBJECT_MSG_ABNORMAL_EXIT_PROCESS, JOB_OBJECT_MSG_ACTIVE_PROCESS_ZERO,
    JOB_OBJECT_MSG_EXIT_PROCESS, JOB_OBJECT_MSG_NEW_PROCESS,
};
use windows_sys::Win32::System::Threading::INFINITE;

type Notify = dyn Fn() + Send + Sync;

#[derive(Default)]
struct Registry {
    last_key: usize,
    callbacks: HashMap<usize, Weak<Notify>>,
}

struct Hub {
    port: Arc<OwnedHandle>,
    registry: Mutex<Registry>,
}

impl Hub {
    fn shared() -> io::Result<Arc<Self>> {
        static SHARED: Mutex<Weak<Hub>> = Mutex::new(Weak::new());
        let mut shared = SHARED.lock().unwrap();
        if let Some(hub) = shared.upgrade() {
            return Ok(hub);
        }
        // SAFETY: INVALID_HANDLE_VALUE creates a new, initially unbound port.
        let raw = unsafe { CreateIoCompletionPort(INVALID_HANDLE_VALUE, null_mut(), 0, 1) };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the newly created handle is owned exclusively by this wrapper.
        let port = Arc::new(unsafe { OwnedHandle::from_raw_handle(raw) });
        let hub = Arc::new(Self {
            port: port.clone(),
            registry: Mutex::default(),
        });
        let weak = Arc::downgrade(&hub);
        thread::Builder::new()
            .name("job-events".into())
            .spawn(move || listen(port, weak))?;
        *shared = Arc::downgrade(&hub);
        Ok(hub)
    }
}

impl Drop for Hub {
    fn drop(&mut self) {
        // Wake the last reader without joining it under a caller's lock.
        // SAFETY: the reader owns a reference to the port; key zero is reserved.
        unsafe { PostQueuedCompletionStatus(self.port.as_raw_handle(), 0, 0, null()) };
    }
}

fn listen(port: Arc<OwnedHandle>, owner: Weak<Hub>) {
    loop {
        let (mut message, mut key, mut data) = (0, 0, null_mut());
        // SAFETY: the port stays open throughout the wait. Job packets use
        // the overlapped field as a numeric PID, never a pointer to dereference.
        let ok = unsafe {
            GetQueuedCompletionStatus(
                port.as_raw_handle(),
                &mut message,
                &mut key,
                &mut data,
                INFINITE,
            )
        };
        if ok == 0 || key == 0 {
            break;
        }
        if !matches!(
            message,
            JOB_OBJECT_MSG_NEW_PROCESS
                | JOB_OBJECT_MSG_EXIT_PROCESS
                | JOB_OBJECT_MSG_ABNORMAL_EXIT_PROCESS
                | JOB_OBJECT_MSG_ACTIVE_PROCESS_ZERO
        ) {
            continue;
        }
        let Some(hub) = owner.upgrade() else { break };
        let callback = hub
            .registry
            .lock()
            .unwrap()
            .callbacks
            .get(&key)
            .and_then(Weak::upgrade);
        drop(hub);
        // No registry lock across user code, even for self-unsubscription.
        if let Some(notify) = callback {
            notify();
        }
    }
}

pub struct Subscription {
    hub: Arc<Hub>,
    key: usize,
    _notify: Arc<Notify>,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.hub
            .registry
            .lock()
            .unwrap()
            .callbacks
            .remove(&self.key);
    }
}

/// Subscribe once per fresh job, before resuming its first process.
/// Use a weak reference to the owning run. A notification already in flight
/// may complete after cancellation, but queued packets cannot target a new run.
pub fn subscribe(
    job: &OwnedHandle,
    notify: impl Fn() + Send + Sync + 'static,
) -> io::Result<Subscription> {
    let hub = Hub::shared()?;
    let notify: Arc<Notify> = Arc::new(notify);
    let key = {
        let mut registry = hub.registry.lock().unwrap();
        let key = registry
            .last_key
            .checked_add(1)
            .ok_or_else(|| io::Error::other("Job notification keys exhausted"))?;
        registry.last_key = key;
        registry.callbacks.insert(key, Arc::downgrade(&notify));
        key
    };
    let sub = Subscription {
        hub,
        key,
        _notify: notify,
    };
    let association = JOBOBJECT_ASSOCIATE_COMPLETION_PORT {
        CompletionKey: without_provenance_mut(key),
        CompletionPort: sub.hub.port.as_raw_handle(),
    };
    // SAFETY: Windows copies the association, both handles are live, and the
    // opaque key contains no address. Dropping sub rolls back on failure.
    let ok = unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectAssociateCompletionPortInformation,
            from_ref(&association).cast(),
            size_of_val(&association) as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(sub)
}

pub fn active(job: &OwnedHandle) -> io::Result<bool> {
    let mut counts = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
    // SAFETY: the output buffer matches JobObjectBasicAccountingInformation.
    let ok = unsafe {
        QueryInformationJobObject(
            job.as_raw_handle(),
            JobObjectBasicAccountingInformation,
            from_mut(&mut counts).cast(),
            size_of_val(&counts) as u32,
            null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(counts.ActiveProcesses != 0)
}

pub fn members(job: &OwnedHandle) -> io::Result<Vec<u32>> {
    // A pointer-aligned flexible array with two DWORD counters before it.
    const HEADER: usize =
        offset_of!(JOBOBJECT_BASIC_PROCESS_ID_LIST, ProcessIdList) / size_of::<usize>();
    let mut local = [0usize; HEADER + 8];
    let mut heap = Vec::new();
    loop {
        let buf: &mut [usize] = if heap.is_empty() {
            &mut local
        } else {
            &mut heap
        };
        let capacity = buf.len() - HEADER;
        // SAFETY: the initialized buffer has the alignment of ULONG_PTR and
        // room for the entire fixed struct plus capacity - 1 additional PIDs.
        let ok = unsafe {
            QueryInformationJobObject(
                job.as_raw_handle(),
                JobObjectBasicProcessIdList,
                buf.as_mut_ptr().cast(),
                size_of_val(buf) as u32,
                null_mut(),
            )
        };
        if ok == 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_MORE_DATA as i32) {
                return Err(error);
            }
        }
        // SAFETY: both header fields are initialized even on ERROR_MORE_DATA.
        let info = unsafe { &*buf.as_ptr().cast::<JOBOBJECT_BASIC_PROCESS_ID_LIST>() };
        let count = info.NumberOfProcessIdsInList as usize;
        let assigned = info.NumberOfAssignedProcesses as usize;
        if ok != 0 && count <= capacity && assigned <= capacity {
            return Ok(buf[HEADER..HEADER + count]
                .iter()
                .map(|&pid| pid as u32)
                .collect());
        }
        // The job can grow between queries. Never return a truncated snapshot.
        let next = (capacity * 2).max(assigned).max(count);
        if next > u32::MAX as usize / size_of::<usize>() - HEADER {
            return Err(io::Error::other("Job process list too large"));
        }
        let length = HEADER + next;
        heap.try_reserve_exact(length - heap.len())
            .map_err(io::Error::other)?;
        heap.resize(length, 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;
    use windows_sys::Win32::System::JobObjects::CreateJobObjectW;

    fn empty_job() -> OwnedHandle {
        // SAFETY: an unnamed, private job with no processes or inherited handles.
        let raw = unsafe { CreateJobObjectW(null(), null()) };
        assert!(!raw.is_null());
        unsafe { OwnedHandle::from_raw_handle(raw) }
    }

    #[test]
    fn shared_port_ignores_cancelled_keys() {
        let first = empty_job();
        let second = empty_job();
        assert!(!active(&first).unwrap());
        assert!(members(&first).unwrap().is_empty());
        let (tx, rx) = mpsc::channel();
        let old_tx = tx.clone();
        let old = subscribe(&first, move || {
            let _ = old_tx.send(1);
        })
        .unwrap();
        let current = subscribe(&second, move || {
            let _ = tx.send(2);
        })
        .unwrap();
        assert!(Arc::ptr_eq(&old.hub, &current.hub));
        let stale = old.key;
        drop(old);
        for key in [stale, current.key] {
            // SAFETY: synthetic empty-job packets on our own live test port.
            let ok = unsafe {
                PostQueuedCompletionStatus(
                    current.hub.port.as_raw_handle(),
                    JOB_OBJECT_MSG_ACTIVE_PROCESS_ZERO,
                    key,
                    null(),
                )
            };
            assert_ne!(ok, 0);
        }
        assert_eq!(rx.recv_timeout(Duration::from_secs(3)).unwrap(), 2);
    }
}
