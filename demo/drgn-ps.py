"""Every process of a crash dump, as drgn sees it: drgn-ps.py DUMP. The symbols are Debian's own (demo/debian.sh)."""
import os
import sys

import drgn
from drgn.helpers.linux import for_each_task

prog = drgn.Program()
prog.set_core_dump(sys.argv[1])
prog.load_debug_info([os.path.expanduser("~/demo/vmlinux")])
for task in for_each_task(prog):
    if task.pid == task.tgid:
        print(task.pid.value_(), task.comm.string_().decode())
