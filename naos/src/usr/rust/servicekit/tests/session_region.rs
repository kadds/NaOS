use servicekit::memory::MemoryObject;
use servicekit::session_region::{RegionError, RegisteredRegionTable, SessionRegionPool};
use servicekit::sys;

fn rw_rights() -> u64 {
    sys::MEMORY_RIGHT_READ | sys::MEMORY_RIGHT_WRITE | sys::MEMORY_RIGHT_MAP
}

#[test]
fn register_read_write_and_bounds_check() {
    let mut table = RegisteredRegionTable::default();
    let mem = MemoryObject::new(8192).expect("mem");
    let id = table.register(mem, 8192, rw_rights()).expect("register");
    let region = table.get(id).expect("get");

    region.write_from(4096, b"naos-ipc").expect("write");
    let mut out = [0u8; 8];
    region.read_into(4096, &mut out).expect("read");
    assert_eq!(&out, b"naos-ipc");

    assert_eq!(
        region.read_into(8190, &mut out),
        Err(RegionError::InvalidArgument)
    );
    assert_eq!(
        region.write_from(u64::MAX - 2, b"abcd"),
        Err(RegionError::InvalidArgument)
    );

    table.unregister(id).expect("unregister");
    assert_eq!(table.unregister(id), Err(RegionError::NotFound));
    assert!(table.get(id).is_err());
    region.read_into(4096, &mut out).expect("in-flight arc safe");
    assert_eq!(&out, b"naos-ipc");
}

#[test]
fn readonly_region_rejects_write() {
    let mut table = RegisteredRegionTable::default();
    let mem = MemoryObject::new(4096).expect("mem");
    let id = table
        .register(mem, 4096, sys::MEMORY_RIGHT_READ | sys::MEMORY_RIGHT_MAP)
        .expect("register ro");
    let region = table.get(id).expect("get");
    assert_eq!(region.write_from(0, b"nope"), Err(RegionError::AccessDenied));
}

#[test]
fn quota_enforces_region_count_and_bytes() {
    let mut table = RegisteredRegionTable::new(2, 8192);
    let m1 = MemoryObject::new(4096).expect("m1");
    let m2 = MemoryObject::new(4096).expect("m2");
    let m3 = MemoryObject::new(4096).expect("m3");
    let id1 = table.register(m1, 4096, rw_rights()).expect("r1");
    let _id2 = table.register(m2, 4096, rw_rights()).expect("r2");
    assert_eq!(
        table.register(m3, 4096, rw_rights()),
        Err(RegionError::QuotaExceeded)
    );
    table.unregister(id1).expect("unreg");
    assert_eq!(table.total_bytes(), 4096);
}

#[test]
fn session_region_pool_slot_lifecycle() {
    let mut pool = SessionRegionPool::new(4096, 2).expect("pool");
    let s0 = pool.acquire_slot().expect("s0");
    let s1 = pool.acquire_slot().expect("s1");
    assert_eq!(pool.acquire_slot(), None);
    pool.write_slot(s0, b"hello").expect("write s0");
    let mut buf = [0u8; 5];
    pool.read_slot(s0, &mut buf).expect("read s0");
    assert_eq!(&buf, b"hello");
    pool.release_slot(s0);
    assert_eq!(pool.acquire_slot(), Some(s0));
    pool.release_slot(s0);
    pool.release_slot(s1);
}
