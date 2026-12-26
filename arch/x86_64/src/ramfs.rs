//! Bounded volatile filesystem used by the early x86 Linux personality.
//!
//! It is intentionally separate from SFS1: writes here live only in RAM and
//! disappear on reboot. The fixed limits are reported as ordinary ENOSPC.

const NODE_COUNT: usize = 32;
const PATH_CAPACITY: usize = 128;
const FILE_CAPACITY: usize = 4096;
const DIRECTORY: u8 = 1;
const REGULAR: u8 = 2;

#[derive(Clone, Copy)]
struct Node {
    used: bool,
    kind: u8,
    mode: u32,
    path_len: usize,
    path: [u8; PATH_CAPACITY],
    data_len: usize,
    data: [u8; FILE_CAPACITY],
}

impl Node {
    const EMPTY: Self = Self {
        used: false,
        kind: 0,
        mode: 0,
        path_len: 0,
        path: [0; PATH_CAPACITY],
        data_len: 0,
        data: [0; FILE_CAPACITY],
    };
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Error {
    NotFound,
    Exists,
    NotDirectory,
    IsDirectory,
    NoSpace,
    Invalid,
}

#[derive(Clone, Copy)]
pub(crate) struct DirectoryEntry {
    pub node: usize,
    pub kind: u8,
    pub name_len: usize,
    pub name: [u8; PATH_CAPACITY],
    pub size: usize,
}

static mut NODES: [Node; NODE_COUNT] = [Node::EMPTY; NODE_COUNT];
static mut INITIALIZED: bool = false;

fn normalize(path: &[u8]) -> Result<([u8; PATH_CAPACITY], usize), Error> {
    let path = path.strip_prefix(b"/").unwrap_or(path);
    let path = path.strip_suffix(b"/").unwrap_or(path);
    if path.len() >= PATH_CAPACITY || path.contains(&0) {
        return Err(Error::Invalid);
    }
    if path
        .split(|byte| *byte == b'/')
        .any(|part| part == b"." || part == b"..")
    {
        return Err(Error::Invalid);
    }
    let mut result = [0; PATH_CAPACITY];
    result[..path.len()].copy_from_slice(path);
    Ok((result, path.len()))
}

fn ensure_initialized() {
    if unsafe { core::ptr::read(core::ptr::addr_of!(INITIALIZED)) } {
        return;
    }
    unsafe {
        let nodes = &mut *core::ptr::addr_of_mut!(NODES);
        for (index, path) in [b"run".as_slice(), b"run/openrc".as_slice()]
            .iter()
            .enumerate()
        {
            nodes[index].used = true;
            nodes[index].kind = DIRECTORY;
            nodes[index].mode = 0o040755;
            nodes[index].path_len = path.len();
            nodes[index].path[..path.len()].copy_from_slice(path);
        }
        for (index, path) in [
            b"run/openrc/softlevel".as_slice(),
            b"run/openrc/krunlevel".as_slice(),
            b"run/openrc/depconfig".as_slice(),
            b"run/openrc/deptree".as_slice(),
        ]
        .iter()
        .enumerate()
        {
            let node = &mut nodes[index + 2];
            node.used = true;
            node.kind = REGULAR;
            node.mode = 0o100644;
            node.path_len = path.len();
            node.path[..path.len()].copy_from_slice(path);
        }
        core::ptr::write(core::ptr::addr_of_mut!(INITIALIZED), true);
    }
}

fn find(path: &[u8]) -> Option<usize> {
    ensure_initialized();
    let (normalized, len) = normalize(path).ok()?;
    let nodes = unsafe { &*core::ptr::addr_of!(NODES) };
    nodes
        .iter()
        .position(|node| node.used && node.path_len == len && node.path[..len] == normalized[..len])
}

fn parent_path(path: &[u8]) -> Result<&[u8], Error> {
    let Some(slash) = path.iter().rposition(|byte| *byte == b'/') else {
        return Err(Error::Invalid);
    };
    if slash == 0 {
        Ok(b"")
    } else {
        Ok(&path[..slash])
    }
}

fn create(path: &[u8], kind: u8) -> Result<usize, Error> {
    ensure_initialized();
    let (normalized, len) = normalize(path)?;
    if len == 0 {
        return Err(Error::Exists);
    }
    if find(&normalized[..len]).is_some() {
        return Err(Error::Exists);
    }
    let parent = parent_path(&normalized[..len])?;
    let parent_index = find(parent).ok_or(Error::NotFound)?;
    if unsafe { core::ptr::read(core::ptr::addr_of!(NODES[parent_index].kind)) } != DIRECTORY {
        return Err(Error::NotDirectory);
    }
    let nodes = unsafe { &mut *core::ptr::addr_of_mut!(NODES) };
    let index = nodes
        .iter()
        .position(|node| !node.used)
        .ok_or(Error::NoSpace)?;
    nodes[index] = Node::EMPTY;
    nodes[index].used = true;
    nodes[index].kind = kind;
    nodes[index].mode = if kind == DIRECTORY {
        0o040000 | 0o755
    } else {
        0o100000 | 0o644
    };
    nodes[index].path_len = len;
    nodes[index].path[..len].copy_from_slice(&normalized[..len]);
    Ok(index)
}

pub(crate) fn mkdir(path: &[u8], mode: u32) -> Result<(), Error> {
    let index = create(path, DIRECTORY)?;
    unsafe {
        core::ptr::write(
            core::ptr::addr_of_mut!(NODES[index].mode),
            0o040000 | (mode & 0o777),
        )
    };
    Ok(())
}

pub(crate) fn open(path: &[u8], create_if_missing: bool, truncate: bool) -> Result<usize, Error> {
    ensure_initialized();
    let mut index = find(path);
    if index.is_none() && create_if_missing {
        index = Some(create(path, REGULAR)?);
    }
    let index = index.ok_or(Error::NotFound)?;
    let nodes = unsafe { &mut *core::ptr::addr_of_mut!(NODES) };
    if nodes[index].kind == DIRECTORY {
        return Err(Error::IsDirectory);
    }
    if truncate {
        nodes[index].data_len = 0;
    }
    Ok(index)
}

pub(crate) fn open_directory(path: &[u8]) -> Result<usize, Error> {
    let index = find(path).ok_or(Error::NotFound)?;
    let nodes = unsafe { &*core::ptr::addr_of!(NODES) };
    if nodes[index].kind != DIRECTORY {
        return Err(Error::NotDirectory);
    }
    Ok(index)
}

pub(crate) fn is_directory(path: &[u8]) -> bool {
    find(path).is_some_and(|index| unsafe {
        core::ptr::read(core::ptr::addr_of!(NODES[index].kind)) == DIRECTORY
    })
}

pub(crate) fn kind(index: usize) -> Option<u8> {
    if index >= NODE_COUNT {
        return None;
    }
    let node = unsafe { &*core::ptr::addr_of!(NODES[index]) };
    node.used.then_some(node.kind)
}

pub(crate) fn mode(index: usize) -> Option<u32> {
    if index >= NODE_COUNT {
        return None;
    }
    let node = unsafe { &*core::ptr::addr_of!(NODES[index]) };
    node.used.then_some(node.mode)
}

pub(crate) fn stat(path: &[u8]) -> Option<(usize, u32, usize)> {
    let index = find(path)?;
    let node = unsafe { &*core::ptr::addr_of!(NODES[index]) };
    Some((index, node.mode, node.data_len))
}

pub(crate) fn chmod(path: &[u8], mode: u32) -> Result<(), Error> {
    let index = find(path).ok_or(Error::NotFound)?;
    unsafe {
        let node = &mut *core::ptr::addr_of_mut!(NODES[index]);
        node.mode = (node.mode & !0o777) | (mode & 0o777);
    }
    Ok(())
}

pub(crate) fn chmod_node(index: usize, mode: u32) -> Result<(), Error> {
    if index >= NODE_COUNT {
        return Err(Error::NotFound);
    }
    let node = unsafe { &mut *core::ptr::addr_of_mut!(NODES[index]) };
    if !node.used {
        return Err(Error::NotFound);
    }
    node.mode = (node.mode & !0o777) | (mode & 0o777);
    Ok(())
}

pub(crate) fn len(index: usize) -> Option<usize> {
    if index >= NODE_COUNT {
        return None;
    }
    let node = unsafe { &*core::ptr::addr_of!(NODES[index]) };
    node.used.then_some(node.data_len)
}

pub(crate) fn read(index: usize, offset: usize, out: &mut [u8]) -> Result<usize, Error> {
    if index >= NODE_COUNT {
        return Err(Error::NotFound);
    }
    let node = unsafe { &*core::ptr::addr_of!(NODES[index]) };
    if !node.used {
        return Err(Error::NotFound);
    }
    if node.kind == DIRECTORY {
        return Err(Error::IsDirectory);
    }
    let count = out.len().min(node.data_len.saturating_sub(offset));
    out[..count].copy_from_slice(&node.data[offset..offset + count]);
    Ok(count)
}

pub(crate) fn write(index: usize, offset: usize, input: &[u8]) -> Result<usize, Error> {
    if index >= NODE_COUNT {
        return Err(Error::NotFound);
    }
    let node = unsafe { &mut *core::ptr::addr_of_mut!(NODES[index]) };
    if !node.used {
        return Err(Error::NotFound);
    }
    if node.kind == DIRECTORY {
        return Err(Error::IsDirectory);
    }
    let end = offset.checked_add(input.len()).ok_or(Error::NoSpace)?;
    if end > FILE_CAPACITY {
        return Err(Error::NoSpace);
    }
    if offset > node.data_len {
        node.data[node.data_len..offset].fill(0);
    }
    node.data[offset..end].copy_from_slice(input);
    node.data_len = node.data_len.max(end);
    Ok(input.len())
}

pub(crate) fn next_child(directory: &[u8], after: usize) -> Option<DirectoryEntry> {
    let directory_index = find(directory)?;
    let directory_node = unsafe { &*core::ptr::addr_of!(NODES[directory_index]) };
    if directory_node.kind != DIRECTORY {
        return None;
    }
    let prefix_len = directory_node.path_len;
    let nodes = unsafe { &*core::ptr::addr_of!(NODES) };
    for (index, node) in nodes.iter().enumerate().skip(after.saturating_add(1)) {
        if !node.used
            || node.path_len <= prefix_len
            || node.path[..prefix_len] != directory_node.path[..prefix_len]
        {
            continue;
        }
        if node.path[prefix_len] != b'/' {
            continue;
        }
        let start = prefix_len + 1;
        let remainder = &node.path[start..node.path_len];
        if remainder.is_empty() || remainder.contains(&b'/') {
            continue;
        }
        let mut name = [0; PATH_CAPACITY];
        name[..remainder.len()].copy_from_slice(remainder);
        return Some(DirectoryEntry {
            node: index,
            kind: node.kind,
            name_len: remainder.len(),
            name,
            size: node.data_len,
        });
    }
    None
}
