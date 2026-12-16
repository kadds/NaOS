//! Resolve a single authorized snapshot of each needed name before running
//! any constructor. Postorder entries describe already checked subgraphs.
use super::{
    DEPENDENCY_DEPTH_LIMIT, MODULE_LIMIT, STATE, UNSUPPORTED, VerifiedImage, dependency_buffer,
    verified_snapshot, with_application_tls,
};
use naos_idl::OwnedHandle;
use naos_sys::loader::{Error, ImageId, Outcome, Stage};

const LIMIT: Outcome = Outcome::new(Error::LimitExceeded, Stage::Dependencies);
const MAX_EDGES: usize = MODULE_LIMIT * 4;
const MAX_BYTES: usize = 64 << 20;

struct Entry {
    name: Vec<u8>,
    source: VerifiedImage,
    // VerifiedImage borrows its source capability, including for revalidation.
    _handle: OwnedHandle,
    depth: usize,
}

struct ChainEntry {
    id: ImageId,
    soname: Option<Vec<u8>>,
}

pub(super) struct Plan {
    entries: Vec<Entry>,
    edges: usize,
    bytes: usize,
}

impl Plan {
    pub fn prepare(root: &VerifiedImage) -> Result<Self, Outcome> {
        let mut plan = Self {
            entries: Vec::new(),
            edges: 0,
            bytes: 0,
        };
        let mut chain = dependency_buffer(DEPENDENCY_DEPTH_LIMIT)?;
        plan.visit(root, &mut chain)?;
        Ok(plan)
    }

    /// Resolve every direct startup dependency as one immutable plan. Keeping
    /// the closure in a single plan lets multiple roots share the same source
    /// snapshot and preserves a postorder load sequence for constructors.
    pub fn prepare_roots(names: &[&[u8]]) -> Result<Self, Outcome> {
        let mut plan = Self {
            entries: Vec::new(),
            edges: 0,
            bytes: 0,
        };
        let mut chain = dependency_buffer(DEPENDENCY_DEPTH_LIMIT)?;
        for &name in names {
            if name.is_empty()
                || name.len() > naos_sys::loader::MAX_NAME
                || name.contains(&b'/')
                || name.contains(&0)
            {
                return Err(Outcome::new(Error::InvalidElf, Stage::Dependencies));
            }
            if plan.entries.iter().any(|entry| entry.name == name) {
                continue;
            }
            let (handle, identity) = resolve(name)?;
            let source = verified_snapshot(&handle, identity)?;
            plan.visit(&source, &mut chain)?;
            let mut owned_name = dependency_buffer(name.len())?;
            owned_name.extend_from_slice(name);
            plan.entries
                .try_reserve(1)
                .map_err(|_| Outcome::new(Error::OutOfMemory, Stage::Dependencies))?;
            plan.entries.push(Entry {
                name: owned_name,
                source,
                _handle: handle,
                depth: 1,
            });
        }
        Ok(plan)
    }

    pub fn get(&self, name: &[u8]) -> Result<&VerifiedImage, Outcome> {
        self.entries
            .iter()
            .find(|entry| entry.name == name)
            .map(|entry| &entry.source)
            .ok_or(Outcome::new(Error::MissingDependency, Stage::Dependencies))
    }

    fn visit(
        &mut self,
        source: &VerifiedImage,
        chain: &mut Vec<ChainEntry>,
    ) -> Result<usize, Outcome> {
        let soname = source.soname();
        if chain.iter().any(|entry| {
            entry.id == source.id()
                || soname.is_some_and(|name| entry.soname.as_deref() == Some(name))
        }) {
            return Err(Outcome::new(Error::DependencyCycle, Stage::Dependencies));
        }
        if chain.len() == DEPENDENCY_DEPTH_LIMIT || self.entries.len() + chain.len() >= MODULE_LIMIT
        {
            return Err(LIMIT);
        }
        self.bytes = self
            .bytes
            .checked_add(source.byte_len())
            .filter(|n| *n <= MAX_BYTES)
            .ok_or(LIMIT)?;
        let names = source.needed_names()?;
        self.edges = self
            .edges
            .checked_add(names.len())
            .filter(|n| *n <= MAX_EDGES)
            .ok_or(LIMIT)?;
        let mut chain_soname = None;
        if let Some(soname) = soname {
            let mut name = dependency_buffer(soname.len())?;
            name.extend_from_slice(soname);
            chain_soname = Some(name);
        }
        chain
            .try_reserve(1)
            .map_err(|_| Outcome::new(Error::OutOfMemory, Stage::Dependencies))?;
        chain.push(ChainEntry {
            id: source.id(),
            soname: chain_soname,
        });
        let mut depth = 1;
        for name in names {
            if chain
                .iter()
                .any(|entry| entry.soname.as_deref() == Some(name))
            {
                return Err(Outcome::new(Error::DependencyCycle, Stage::Dependencies));
            }
            let child_depth =
                if let Some(entry) = self.entries.iter().find(|e| e.name == name) {
                    entry.depth
                } else {
                    let (handle, source_identity) = resolve(name)?;
                    let child = verified_snapshot(&handle, source_identity)?;
                    let depth = self.visit(&child, chain)?;
                    if let Some(soname) = child.soname() {
                        if self.entries.iter().any(|e| {
                            e.source.soname() == Some(soname) && e.source.id() != child.id()
                        }) {
                            return Err(Outcome::new(Error::IdentityConflict, Stage::Dependencies));
                        }
                    }
                    let mut owned_name = dependency_buffer(name.len())?;
                    owned_name.extend_from_slice(name);
                    self.entries
                        .try_reserve(1)
                        .map_err(|_| Outcome::new(Error::OutOfMemory, Stage::Dependencies))?;
                    self.entries.push(Entry {
                        name: owned_name,
                        source: child,
                        _handle: handle,
                        depth,
                    });
                    depth
                };
            if chain.len() + child_depth > DEPENDENCY_DEPTH_LIMIT {
                return Err(LIMIT);
            }
            depth = depth.max(1 + child_depth);
        }
        chain.pop();
        Ok(depth)
    }
}

fn resolve(name: &[u8]) -> Result<(OwnedHandle, naos_sys::loader::SourceIdentity), Outcome> {
    let resolver = STATE.with(|table| table.path_resolver).ok_or(UNSUPPORTED)?;
    let mut handle = naos_sys::HANDLE_INVALID;
    let mut source_identity = naos_sys::loader::SourceIdentity::default();
    let outcome = with_application_tls(|| unsafe {
        resolver(name.as_ptr(), name.len(), &mut handle, &mut source_identity)
    });
    outcome.into_result()?;
    if handle == naos_sys::HANDLE_INVALID {
        return Err(Outcome::new(Error::AccessDenied, Stage::Source));
    }
    Ok((unsafe { OwnedHandle::from_raw(handle) }, source_identity))
}
