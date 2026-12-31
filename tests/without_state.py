"""Makes a copy of a point's memory (cold-read copy) that has no state of the processors."""
import gzip
import struct
import sys

raw = gzip.open(sys.argv[1]).read()
size, runs, left_out, state = struct.unpack_from("<4Q", raw, 8)
at = 40 + 16 * (runs + left_out)
with gzip.open(sys.argv[2], "wb", compresslevel=1) as out:
    out.write(raw[:8] + struct.pack("<4Q", size, runs, left_out, 0) + raw[40:at] + raw[at + state:])
