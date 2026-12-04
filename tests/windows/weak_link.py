"""A loopback-only UDP bottleneck shared by the real audio and video QUIC connections."""
import heapq
import itertools
import random
import select
import socket
import threading
import time


class WeakLink:
    def __init__(self, port):
        self.host = ("127.0.0.1", port)
        self.front = self.socket()
        self.address = "127.0.0.1:" + str(self.front.getsockname()[1])
        self.stopping = threading.Event()
        self.bytes = self.drops = self.packets = 0
        self.worker = threading.Thread(target=self.run)

    @staticmethod
    def socket():
        sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        sock.bind(("127.0.0.1", 0))
        return sock

    def __enter__(self):
        self.worker.start()
        return self

    def __exit__(self, *_):
        self.stopping.set()
        self.worker.join()
        self.front.close()

    def run(self):
        routes, clients, pending = {}, {}, []
        serial = itertools.count()
        rng = random.Random(934)
        available = [0., 0.]
        last_due = [0., 0.]
        try:
            while not self.stopping.is_set():
                now = time.perf_counter()
                while pending and pending[0][0] <= now:
                    _, _, out, addr, data = heapq.heappop(pending)
                    out.sendto(data, addr)
                    if out is self.front:
                        self.bytes += len(data)
                timeout = max(0, min(0.01, pending[0][0] - now)) if pending else 0.01
                ready, _, _ = select.select([self.front, *clients], [], [], timeout)
                for source in ready:
                    try:
                        data, peer = source.recvfrom(65535)
                    except ConnectionResetError:  # Late ICMP after a helper exits.
                        continue
                    down = int(source is not self.front)
                    if down:
                        out, addr = self.front, clients[source]
                    else:
                        if peer not in routes:
                            routes[peer] = self.socket()
                            clients[routes[peer]] = peer
                        out, addr = routes[peer], self.host
                    self.packets += 1
                    now = time.perf_counter()
                    if rng.random() < 0.01 or available[down] > now + 0.10:
                        self.drops += 1
                        continue
                    # 1.5 Mbps each direction, 20-32 ms one way, 100 ms queue.
                    available[down] = max(now, available[down]) + (len(data) + 28) * 8 / 1_500_000
                    due = max(last_due[down], available[down] + 0.020 + rng.uniform(0, 0.012))
                    last_due[down] = due
                    heapq.heappush(pending, (due, next(serial), out, addr, data))
        finally:
            for sock in clients:
                sock.close()
