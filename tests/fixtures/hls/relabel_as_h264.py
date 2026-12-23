"""Relabel the MPEG-2 video stream of a transport stream as H.264 in its PMT."""
import sys

def crc32_mpeg2(data):
    crc = 0xFFFFFFFF
    for byte in data:
        crc ^= byte << 24
        for _ in range(8):
            crc = ((crc << 1) ^ 0x04C11DB7 if crc & 0x80000000 else crc << 1) & 0xFFFFFFFF
    return crc

src, dst = sys.argv[1:3]
ts = bytearray(open(src, "rb").read())
pmt_pid = None
for at in range(0, len(ts), 188):
    pkt = memoryview(ts)[at:at + 188]
    pid = ((pkt[1] & 0x1F) << 8) | pkt[2]
    if not pkt[1] & 0x40 or pid not in (0, pmt_pid):
        continue
    body = 4 + (1 + pkt[4] if pkt[3] & 0x20 else 0)
    table = body + 1 + pkt[body]
    length = ((pkt[table + 1] & 0x0F) << 8) | pkt[table + 2]
    end = table + 3 + length - 4
    if pid == 0:
        pmt_pid = ((pkt[table + 10] & 0x1F) << 8) | pkt[table + 11]
        continue
    es = table + 12 + (((pkt[table + 10] & 0x0F) << 8) | pkt[table + 11])
    while es < end:
        if pkt[es] == 0x02:
            pkt[es] = 0x1B
        es += 5 + (((pkt[es + 3] & 0x0F) << 8) | pkt[es + 4])
    pkt[end:end + 4] = crc32_mpeg2(bytes(pkt[table:end])).to_bytes(4, "big")
open(dst, "wb").write(ts)
