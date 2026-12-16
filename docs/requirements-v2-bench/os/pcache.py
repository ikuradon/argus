# Page-cache residency of every file under a directory (mincore), like fincore. Prints MiB.
#   pcache.py <dir>   (run where the files are readable, e.g. inside the rootless docker userns)
import ctypes, mmap, os, sys

libc = ctypes.CDLL("libc.so.6", use_errno=True)
libc.mmap.restype = ctypes.c_void_p
libc.mmap.argtypes = [ctypes.c_void_p, ctypes.c_size_t, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_long]
PAGE = mmap.PAGESIZE
total = resident = 0
for base, _, files in os.walk(sys.argv[1]):
  for name in files:
    path = os.path.join(base, name)
    size = os.path.getsize(path)
    if size == 0:
      continue
    total += size
    with open(path, "rb") as f:
      addr = libc.mmap(None, ctypes.c_size_t(size), mmap.PROT_READ, mmap.MAP_SHARED, f.fileno(), ctypes.c_long(0))
      if addr in (None, ctypes.c_void_p(-1).value):
        continue
      pages = (size + PAGE - 1) // PAGE
      vec = (ctypes.c_ubyte * pages)()
      if libc.mincore(ctypes.c_void_p(addr), ctypes.c_size_t(size), vec) == 0:
        resident += sum(v & 1 for v in vec) * PAGE
      libc.munmap(ctypes.c_void_p(addr), ctypes.c_size_t(size))
print(f"files_mib\t{total / 2**20:.0f}\nresident_mib\t{resident / 2**20:.0f}")
