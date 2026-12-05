"""Run from an x64 VS developer shell after build-windows.ps1 (Python + Pillow)."""
import base64
from contextlib import nullcontext
import ctypes
import io
import json
import msvcrt
import os
import queue
import struct
import subprocess
import sys
import threading
import time
import zipfile
from pathlib import Path
from tempfile import TemporaryDirectory

from PIL import Image
from weak_link import WeakLink
from weak_host import single_path_host
from viewer_decoder import nal, padded, parameter_sets, picture, ue

tests = Path(__file__).resolve().parent
build = Path(sys.argv[1]).resolve()
legacy = "--legacy-host" in sys.argv[2:]
weak = "--weak" in sys.argv[2:]
interrupted = "--interrupted" in sys.argv[2:]
preview_recovery = "--preview-recovery" in sys.argv[2:]
be = struct.Struct(">I")


def record(kind, body):
    return be.pack(1 + len(body)) + bytes([kind]) + body


def clock_record(field, timestamp):
    return record(10, json.dumps({field: round(timestamp * 1_000_000)}).encode())


def units(nals):
    return b"".join(be.pack(len(n)) + n for n in nals)


width, height = 1920, 1080
fmt = record(1, units(parameter_sets(width, height, low_delay=True)))
# The weak-link fixture uses flat intra16x16 macroblocks instead of a 3 MB raw IDR.
intra_header = ue(0) + ue(2) + ue(0) + "0000" + ue(0) + "0000" + "00" + ue(0) + ue(1)
intra_blocks = (ue(3) + "111") * (((width+15)//16) * ((height+15)//16))
keyframe = nal(0x65, padded(intra_header + intra_blocks + "1")) if weak else picture(width, height, 0)
first = record(9, be.pack(0) + b"\1" + units([keyframe]))
mb_count = ((width + 15) // 16) * ((height + 15) // 16)
predicted = []
for n in range(16):
    pos = n * 7
    header = ue(0) * 3 + format(n, "04b") + format(n * 2 % 16, "04b") + "000" + ue(0) + ue(1) + ue(pos) + ue(30)
    pixels = bytes([180 if n % 2 else 70]) * 256 + bytes([128]) * 128
    raw = padded(header) + pixels
    changed = 1
    if weak:
        # About 0.75 Mbps of video at 120 fps, sharing the shaped link with AAC,
        # redundancy, QUIC overhead and retransmissions.
        raw += padded(ue(0) + ue(30)) + pixels
        changed += 1
    raw += padded(ue(mb_count-pos-changed) + "1")
    predicted.append(units([nal(0x41, raw)]))


def stream_video(endpoint, request, frame_limit=None):
    fps = request["fps"]
    with open(endpoint, "r+b", buffering=0) as pipe:
        if request["display"] == 8:
            time.sleep(0.5)  # Force the live preview to win this race.
        pipe.write(fmt)
        pipe.write(first)
        start = time.perf_counter()
        handle = ctypes.c_void_p(msvcrt.get_osfhandle(pipe.fileno()))
        available = ctypes.c_ulong()
        for index in range(1, frame_limit or fps * 90):
            pts = start + index / fps
            time.sleep(max(0, pts - time.perf_counter()))
            if index % (fps // 10) == 1:
                pipe.write(clock_record("videoPTSUs", pts))
            pipe.write(record(9, be.pack(index) + b"\0" + predicted[index % 16]))
            if ctypes.windll.kernel32.PeekNamedPipe(handle, None, 0, None, ctypes.byref(available), None) and available.value:
                pipe.read(available.value)


audio_acks = []


def empty_stream(endpoint):
    with open(endpoint, "r+b", buffering=0):
        pass


def failed_video(endpoint):
    with open(endpoint, "r+b", buffering=0) as pipe:
        pipe.write(record(3, b"capture_failed"))


def stream_audio(endpoint, fixture):
    with open(endpoint, "r+b", buffering=0) as pipe, fixture.open("rb") as data:
        size = be.unpack(data.read(4))[0]
        header = data.read(size)
        timed = header[1:5] == b"aace"
        print(f"AAC fixture {header[1:5]!r}, {be.unpack(header[11:15])[0]} frames per packet", flush=True)
        if not timed:
            # Exercise the ES descriptor cookie and a host without audio clock records.
            cookie = header[15:]
            descriptor = bytes([3,20+len(cookie),0,1,0,4,15+len(cookie)]) + bytes(13) + bytes([5,len(cookie)]) + cookie
            header = header[:15] + descriptor
        if timed and not legacy and not interrupted:
            pipe.write(record(10, b'{"audioFeedback":true}'))
        pipe.write(be.pack(len(header)) + header)
        handle = ctypes.c_void_p(msvcrt.get_osfhandle(pipe.fileno()))
        available = ctypes.c_ulong()
        ack_buffer = b""
        duration = be.unpack(header[11:15])[0] / 48000
        samples = []
        while size_bytes := data.read(4):
            samples.append(data.read(be.unpack(size_bytes)[0])[5:])
        start = time.perf_counter()
        for index in range(10000):
            pts = start + index * duration
            time.sleep(max(0, pts - time.perf_counter()))
            if timed and index % 24 == 0:
                pipe.write(clock_record("audioPTSUs", pts))
            pipe.write(record(6, be.pack(index) + samples[index % len(samples)]))
            if ctypes.windll.kernel32.PeekNamedPipe(handle, None, 0, None, ctypes.byref(available), None) and available.value:
                ack_buffer += pipe.read(available.value)
                while len(ack_buffer) >= 9:
                    assert timed and ack_buffer[:5] == record(1, bytes(4))[:5]
                    audio_acks.append(be.unpack(ack_buffer[5:9])[0])
                    ack_buffer = ack_buffer[9:]


def start_writer(func, *args):
    def run():
        try:
            func(*args)
        except BrokenPipeError:
            pass
        except OSError as exc:
            if exc.winerror not in (109, 232, 233) and exc.errno != 22:
                raise
    threading.Thread(target=run, daemon=True).start()


with TemporaryDirectory(dir=build, prefix="av-check-") as temp:
    folder = Path(temp)
    with zipfile.ZipFile(build / "KoKo-Windows-x64.zip") as archive:
        assert archive.testzip() is None
        archive.extractall(folder)
    fdk = build / "fdk-aac-2.0.3"
    encoder = folder / "fixture.exe"
    subprocess.run(["cl", "/nologo", "/O2", "/MT", "/EHsc", "/D_CRT_SECURE_NO_WARNINGS",
                    "/I" + str(fdk/"libAACenc/include"), "/I" + str(fdk/"libSYS/include"),
                    "/Fe" + str(encoder), tests/"audio_fixture.cpp", "/link", build/"fdk-aac-2.0.3-msvc-x64/fdk.lib"],
                   cwd=folder, check=True)
    for aot in [39, 2]:
        subprocess.run([encoder, str(aot), folder/f"{aot}.audio", "64000" if weak else "128000"], check=True)
    if weak:
        subprocess.run([sys.executable, tests/"audio_concealment.py", folder], check=True, timeout=15)
    wpf = Path(os.environ["WINDIR"]) / "Microsoft.NET/Framework64/v4.0.30319/WPF"
    viewer = folder / "AudioSessionCheck.exe"
    subprocess.run([wpf.parent/"csc.exe", "/nologo", "/codepage:65001", "/platform:x64", "/out:"+str(viewer),
                    "/r:"+str(wpf.parent/"System.Xaml.dll"),
                    *["/r:"+str(wpf/lib) for lib in ("WindowsBase.dll","PresentationFramework.dll","PresentationCore.dll")],
                    tests/"AudioSessionCheck.cs"], check=True)
    frames = io.BytesIO()
    Image.new("RGB", (960, 540), "#306b98").save(frames, format="JPEG")
    jpeg = base64.b64encode(frames.getvalue()).decode()
    invites = queue.Queue()
    audio_requests, video_requests = [], []
    displays = [dict(id=i, name=f"Screen {i}", width=width, height=height) for i in (7, 8)]
    daemon = folder/"koko-daemon.exe"
    if legacy:
        daemon = Path(sys.argv[sys.argv.index("--legacy-host")+1]).resolve()
    if weak:
        daemon = Path(sys.argv[sys.argv.index("--host")+1]).resolve() if "--host" in sys.argv else single_path_host(folder)
    host = subprocess.Popen([daemon,"serve-pair",folder/"host.key","127.0.0.1:0","--app-desktop","AV fixture"],
                            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                            text=True, encoding="utf8", creationflags=subprocess.CREATE_NO_WINDOW)
    def serve():
        for line in host.stdout:
            if line.startswith("Pair invite: "):
                invites.put(line.split(": ", 1)[1].strip())
            if not line.startswith("Desktop request: "):
                continue
            serial, body = line.split(": ", 1)[1].split(" ", 1)
            request = json.loads(body)
            result = {"status": "ok"}
            action = request["action"]
            if action == "displays":
                result = dict(status="displays", video=True, host_name="Fixture", displays=displays)
            elif action == "capture":
                result = dict(status="image", format="jpeg", image=jpeg, width=960, height=540)
            elif action == "video":
                video_requests.append((request["display"],request["fps"]))
                if preview_recovery and len(video_requests) <= 3:
                    start_writer(failed_video, request["video_socket"])
                elif interrupted and len(video_requests) == 1:
                    assert request.get("feedback")
                    start_writer(empty_stream, request["video_socket"])
                else:
                    if interrupted:
                        assert not request.get("feedback")
                    limit = 2 * request["fps"] if interrupted and len(video_requests) == 2 else None
                    start_writer(stream_video, request["video_socket"], request, limit)
            elif action == "audio":
                if interrupted and request.get("feedback"):
                    start_writer(empty_stream, request["video_socket"])
                else:
                    assert bool(request.get("timestamps")) == (not interrupted)
                    aot = 2 if audio_requests else 39
                    audio_requests.append(aot)
                    start_writer(stream_audio, request["video_socket"],folder/f"{aot}.audio")
            host.stdin.write(f"desktop-reply {serial} " + json.dumps(result) + "\n")
            host.stdin.flush()
    try:
        threading.Thread(target=serve, daemon=True).start()
        key = folder/"viewer.key"
        pair = subprocess.run([folder/"koko-agent.exe","pair",key,"-","--quiet","--name","AV test"],
                              input=invites.get(timeout=15)+"\n", capture_output=True, text=True, check=True, timeout=20)
        peer = json.loads(pair.stdout)
        address = peer["address"]
        context = WeakLink(int(address.rsplit(":", 1)[1])) if weak else nullcontext()
        with context as link:
            subprocess.run([viewer,key,peer["host_id"],link.address if weak else address,
                            "weak" if weak else "preview-recovery" if preview_recovery else "lan"],check=True,timeout=150)
        if legacy or interrupted:
            assert not audio_acks, "Legacy sender received unexpected feedback"
        else:
            assert len(audio_acks) > 100 and audio_acks == sorted(set(audio_acks)), len(audio_acks)
        if weak:
            print(f"Shaped UDP forwarded {link.bytes} downlink bytes, dropped {link.drops}/{link.packets} datagrams")
            assert link.bytes > 1_000_000 and link.drops > 20
        expected = [(7,120)] * (4 if preview_recovery else 3 if interrupted else 1) + [(8,120),(8,165)]
        assert video_requests == expected, video_requests
        assert audio_requests == [39,2], audio_requests
    finally:
        host.stdin.close()
        host.terminate()
        host.wait()
