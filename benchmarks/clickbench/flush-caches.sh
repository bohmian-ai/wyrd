#!/usr/bin/env bash
# OS page-cache flush helper for ClickBench cold query runs.
#
# Modes:
#   1. Global kernel drop (official ClickHouse/ClickBench procedure):
#      Used automatically when /proc/sys/vm/drop_caches is writable (root) or
#      via passwordless `sudo -n tee /proc/sys/vm/drop_caches`.
#      Prints `CACHE_FLUSH_MODE=kernel_drop_caches`.
#   2. Unprivileged Linux directory eviction (diagnostic / local non-root):
#      Blocked when CLICKBENCH_REQUIRE_GLOBAL_CACHE_DROP=1. Otherwise runs
#      `sync`, walks every provided directory (failing closed on any traversal,
#      unreadable file, symlink, fsync, fadvise, mmap, or mincore error),
#      evicts every regular file via `POSIX_FADV_DONTNEED`, and verifies 0
#      resident pages via `mincore(2)` AFTER eviction.
#      Prints `CACHE_FLUSH_MODE=fadvise_data_dir`.
set -euo pipefail

if [[ -w /proc/sys/vm/drop_caches ]]; then
  sync
  echo 3 > /proc/sys/vm/drop_caches
  echo "CACHE_FLUSH_MODE=kernel_drop_caches"
  exit 0
fi

if command -v sudo >/dev/null 2>&1 && sudo -n test -w /proc/sys/vm/drop_caches 2>/dev/null; then
  sync
  echo 3 | sudo -n tee /proc/sys/vm/drop_caches >/dev/null
  echo "CACHE_FLUSH_MODE=kernel_drop_caches"
  exit 0
fi

if [[ "${CLICKBENCH_REQUIRE_GLOBAL_CACHE_DROP:-0}" == "1" ]]; then
  echo "[clickbench] error: CLICKBENCH_REQUIRE_GLOBAL_CACHE_DROP=1 requires writable /proc/sys/vm/drop_caches (root or passwordless sudo)" >&2
  exit 1
fi

if [[ "$(uname -s)" != "Linux" ]]; then
  echo "[clickbench] error: OS page-cache flush requires Linux (or root /proc/sys/vm/drop_caches); unsupported on $(uname -s)" >&2
  exit 1
fi

if [[ "$#" -lt 1 ]]; then
  echo "[clickbench] error: non-root page-cache flush requires at least one existing data directory argument" >&2
  exit 1
fi

for dir in "$@"; do
  if [[ -z "$dir" || ! -d "$dir" ]]; then
    echo "[clickbench] error: flush target is not an existing directory: '${dir}'" >&2
    exit 1
  fi
done

sync
python3 - "$@" <<'PY'
import ctypes, mmap, os, stat, sys

dirs = sys.argv[1:]
libc = ctypes.CDLL("libc.so.6", use_errno=True)
page_size = os.sysconf("SC_PAGE_SIZE")

file_count = 0
total_pages = 0
remaining_pages = 0

def on_walk_error(err: OSError) -> None:
    raise RuntimeError(f"directory traversal failed during cache flush: {err}")

for data_dir in dirs:
    for root, subdirs, files in os.walk(data_dir, onerror=on_walk_error, followlinks=False):
        for dname in subdirs:
            dpath = os.path.join(root, dname)
            if os.path.islink(dpath):
                raise RuntimeError(f"refusing to skip directory symlink inside data dir during cache flush: {dpath}")
        for name in files:
            path = os.path.join(root, name)
            st = os.lstat(path)
            if stat.S_ISLNK(st.st_mode):
                raise RuntimeError(f"refusing to skip symlink inside data dir during cache flush: {path}")
            if not stat.S_ISREG(st.st_mode):
                continue
            size = st.st_size
            if size == 0:
                continue
            fd = os.open(path, os.O_RDONLY)
            try:
                os.fsync(fd)
                os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)
                n_pages = (size + page_size - 1) // page_size
                vec = (ctypes.c_ubyte * n_pages)()
                m = mmap.mmap(fd, size, access=mmap.ACCESS_COPY)
                try:
                    addr = ctypes.addressof(ctypes.c_char.from_buffer(m))
                    rc = libc.mincore(ctypes.c_void_p(addr), ctypes.c_size_t(size), vec)
                    if rc != 0:
                        errno = ctypes.get_errno()
                        raise OSError(errno, os.strerror(errno), path)
                    remaining_pages += sum(b & 1 for b in vec)
                    total_pages += n_pages
                finally:
                    m.close()
                file_count += 1
            finally:
                os.close(fd)

if remaining_pages > 0:
    print(
        f"[clickbench] error: {remaining_pages}/{total_pages} pages remained resident across {file_count} files after POSIX_FADV_DONTNEED",
        file=sys.stderr,
    )
    sys.exit(2)
PY
echo "CACHE_FLUSH_MODE=fadvise_data_dir"
