#!/usr/bin/env python3
import os, sys
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import sfs_inject as S

img = S.Image(sys.argv[1])
path = sys.argv[2].strip("/")

def resolve(path):
    node = img.root
    if not path:
        return node
    for part in path.split("/"):
        node = img.find_entry(node, part)
        if node is None:
            return None
    return node

def read(node):
    kind, size, blocks, ind, dbl, tri = img.inode(node)
    if kind == S.INODE_KIND_SYMLINK:
        # symlink target stored in data
        data = b"".join(bytes(img.data[b*512:(b+1)*512]) for b in img.block_list(blocks, ind, dbl, tri))
        return ("symlink", data[:size])
    data = b"".join(bytes(img.data[b*512:(b+1)*512]) for b in img.block_list(blocks, ind, dbl, tri))
    return ("file" if kind == S.INODE_KIND_FILE else "kind%d" % kind, data[:size])

node = resolve(path)
if node is None:
    print("NOT FOUND", path); sys.exit(1)
kind, data = read(node)
if len(sys.argv) > 3 and sys.argv[3] == "size":
    print(kind, len(data)); sys.exit(0)
if len(sys.argv) > 3 and sys.argv[3] == "list":
    # directory listing
    for b in img.dir_blocks(node):
        start = b*512
        for slot in range(16):
            e = start + slot*32
            ino = int.from_bytes(img.data[e:e+4], "little")
            if ino == 0: continue
            name = img.entry_name(e).decode("utf-8", "replace")
            k, size, *_ = img.inode(ino)
            print(k, ino, size, name)
    sys.exit(0)
sys.stdout.buffer.write(data)
