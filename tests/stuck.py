import http.server
import threading
import time

accounts, ledger = threading.Lock(), threading.Lock()


def pay():
    with accounts:
        time.sleep(1)
        with ledger:
            pass


def audit():
    with ledger:
        time.sleep(1)
        with accounts:
            pass


threading.Thread(target=pay, name="pay").start()
threading.Thread(target=audit, name="audit").start()
http.server.ThreadingHTTPServer(("", 8080), http.server.SimpleHTTPRequestHandler).serve_forever()
