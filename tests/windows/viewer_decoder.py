"""Exercise the packaged MF decoder with known H.264 pixels, including macroblock cropping."""
import ctypes as ct
import sys
from pathlib import Path


def ue(value):
    bits = bin(value + 1)[2:]
    return "0" * (len(bits) - 1) + bits


def packed(bits):
    return bytes(int(bits[i:i + 8], 2) for i in range(0, len(bits), 8))


def padded(bits):
    return packed(bits + "0" * (-len(bits) % 8))


def nal(kind, rbsp):
    # Emulation prevention must operate on the RBSP, including PCM samples.
    output = bytearray([kind])
    zeroes = 0
    for byte in rbsp:
        if zeroes == 2 and byte <= 3:
            output.append(3)
            zeroes = 0
        output.append(byte)
        zeroes = zeroes + 1 if byte == 0 else 0
    return bytes(output)


def parameter_sets(width, height, low_delay=False):
    columns, rows = (width + 15) // 16, (height + 15) // 16
    crop = ue(0) + ue((columns * 16 - width) // 2) + ue(0) + ue((rows * 16 - height) // 2)
    # The AV fixture has no B pictures. Signal zero reorder frames explicitly so
    # hardware decoders need not reserve a display-order queue for its level.
    vui = "1" + "0" * 8 + "11" + ue(2) + ue(1) + ue(16)*2 + ue(0) + ue(1) if low_delay else "0"
    sps = bytes([66, 192, 51]) + padded(ue(0) * 4 + ue(1) + "0" + ue(columns - 1) +
                                        ue(rows - 1) + "111" + crop + vui + "1")
    pps = padded(ue(0) * 2 + "00" + ue(0) * 3 + "000" + ue(0) * 3 + "1001")
    return [nal(0x67, sps), nal(0x68, pps)]


def picture(width, height, index):
    columns, rows = (width + 15) // 16, (height + 15) // 16
    header = ue(0) + ue(2) + ue(0) + "0000" + ue(index % 2) + "0000" + "00" + ue(0) + ue(1)
    body = bytearray()
    for row in range(rows):
        for col in range(columns):
            body.extend(padded(header + ue(25)))
            header = ""
            # A neutral monochrome checkerboard, inverted on every access unit.
            body.extend(bytes([235 if (row + col + index) % 2 else 16]) * 256 + bytes([128]) * 128)
    return nal(0x65, body + b"\x80")


def decode(dll, width, height, gpu):
    handle = ct.c_void_p()
    result = dll.koko_open(0, gpu, width, height, 144, ct.byref(handle))
    assert result == 0, f"open: {result & 0xffffffff:08x}"
    output = []
    try:
        for index in range(6):
            nals = (parameter_sets(width, height) if not index else []) + [picture(width, height, index)]
            sample = b"".join(b"\0\0\0\1" + n for n in nals)
            result = dll.koko_submit(handle, sample, len(sample))
            assert result == 0, f"submit: {result & 0xffffffff:08x}"
            while True:
                ptr = ct.c_void_p()
                w, h, hw = ct.c_int(), ct.c_int(), ct.c_int()
                hr = dll.koko_read(handle, ct.byref(ptr), ct.byref(w), ct.byref(h), ct.byref(hw))
                if hr == 1:
                    break
                assert hr == 0, f"read: {hr & 0xffffffff:08x}"
                assert (w.value, h.value) == (width, height), (w.value, h.value)
                first = ct.string_at(ptr, 4)
                other = ct.string_at(ptr.value + 16 * 4, 4)
                assert abs(first[0] - other[0]) > 210 and first[:3] == first[:1] * 3, (first, other)
                output.append(first[0])
                actual_gpu = hw.value
        assert len(output) >= 4 and all(abs(a - b) > 210 for a, b in zip(output, output[1:])), output
        print(f"{width}x{height}, {len(output)} decoded frames, D3D11={actual_gpu}")
    finally:
        dll.koko_close(handle)


if __name__ == "__main__":
    decoder = ct.CDLL(str(Path(sys.argv[1]).resolve()))
    for use_gpu in [0, 1]:
        decode(decoder, 638, 358, use_gpu)
