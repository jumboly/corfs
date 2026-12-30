#!/bin/sh
# Makes the volumes for the tests: testvol.gz, a small NTFS volume with 4 KiB clusters
# (as Windows formats by default), and testvol512.gz, with 512-byte clusters, whose
# file records may span two fragments of $MFT. Needs mkntfs, ntfs-3g, a FUSE mount and
# python3, e.g. in a container:
#   docker run --rm --privileged -v "$PWD:/out" ubuntu:24.04 sh /out/make-testvol.sh
set -eu
command -v mkntfs >/dev/null || { apt-get update -qq && apt-get install -y -qq ntfs-3g attr python3 >/dev/null; }
# mkntfs puts its boot program (from ntfs-3g, GPL) into the boot sector, and that into its
# backup in the last sector. Nothing here boots, and the test data should not carry it: the
# program and its message are replaced with zeros, the fields before them and the signature
# after them kept.
blank_boot_code() {
    python3 - "$1" <<'PY'
import os, sys
with open(sys.argv[1], "r+b") as f:
    for sector in (0, os.path.getsize(sys.argv[1]) - 512):
        f.seek(sector)
        boot = f.read(512)
        assert boot[3:11] == b"NTFS    " and boot[510:] == b"\x55\xaa"
        f.seek(sector + 0x54)
        f.write(bytes(0x1FE - 0x54))
PY
}

img=/tmp/testvol
rm -f $img
dd if=/dev/zero of=$img bs=1M count=8 2>/dev/null
mkntfs -q -c 4096 -L testvol -F $img
mkdir -p /mnt/t
ntfs-3g -o streams_interface=windows,compression $img /mnt/t
cd /mnt/t

# Everything a plain pack reads.
mkdir plain plain/many plain/empty-dir
: > plain/empty-file
printf 12345 > plain/resident
# Too large to be resident in a 1 KiB file record.
i=0; while [ $i -lt 600 ]; do printf 12345; i=$((i+1)); done > plain/nonresident
# Data, a hole, data.
printf 12345 > plain/sparse
printf 11111 | dd of=plain/sparse bs=1 seek=500000 conv=notrunc 2>/dev/null
# Several clusters, not repetitive.
i=0; while [ $i -lt 20000 ]; do echo "line $i"; i=$((i+1)); done > plain/big
# Two names of one file.
printf linked > plain/hardlink-a
ln plain/hardlink-a plain/hardlink-b
# An alternate data stream, which a pack ignores.
printf main > plain/with-stream
printf other > plain/with-stream:extra
# Enough entries for the directory index to need an index allocation.
i=0; while [ $i -lt 300 ]; do printf "$i" > plain/many/f$i; i=$((i+1)); done
printf caf > "plain/caf$(printf '\303\251')"

# Compressed (LZNT1): read decompressed, as the OS reads it.
mkdir compressed compressed/dir
setfattr -h -v 0x00000800 -n system.ntfs_attrib_be compressed/dir
i=0; while [ $i -lt 4000 ]; do echo "compress me $i"; i=$((i+1)); done > compressed/dir/file

# Patched below: only the first 1000 bytes initialized (the rest reads as zeros), and
# encrypted. ntfs-3g makes neither.
mkdir vdl encrypted
i=0; while [ $i -lt 1500 ]; do printf vdl.; i=$((i+1)); done > vdl/file
i=0; while [ $i -lt 1500 ]; do printf enc.; i=$((i+1)); done > encrypted/file

# What a pack refuses.
# A reparse point. Not `ln -s`: ntfs-3g makes an Interix symlink by default, a plain
# file to Windows. The tag (Microsoft bit set, so no GUID) and data are arbitrary.
mkdir reparse
printf data > reparse/file
setfattr -n system.ntfs_reparse_data -v 0x990000800400000061626364 reparse/file

cd /
umount /mnt/t
vdl=$(ntfsinfo -F /vdl/file $img | sed -n 's/^Dumping Inode \([0-9]*\).*/\1/p')
enc=$(ntfsinfo -F /encrypted/file $img | sed -n 's/^Dumping Inode \([0-9]*\).*/\1/p')
python3 - $img $vdl $enc <<'PY'
import struct, sys
img, vdl, enc = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
f = open(img, "r+b")
boot = f.read(512)
cluster = struct.unpack_from("<H", boot, 11)[0] * boot[13]
mft = struct.unpack_from("<Q", boot, 0x30)[0] * cluster
def patch(number, edit):
    # A fresh small volume: $MFT starts contiguous, so record n is at n KiB into it.
    at = mft + number * 1024
    f.seek(at)
    rec = bytearray(f.read(1024))
    assert rec[:4] == b"FILE"
    a = struct.unpack_from("<H", rec, 0x14)[0]
    while struct.unpack_from("<I", rec, a)[0] != 0xFFFFFFFF:
        for off, fmt, fn in edit(rec, a):
            # Not where the update sequence keeps its check value.
            assert all((off + i) % 512 < 510 for i in range(struct.calcsize(fmt)))
            struct.pack_into(fmt, rec, off, fn(struct.unpack_from(fmt, rec, off)[0]))
        a += struct.unpack_from("<I", rec, a + 4)[0]
    f.seek(at)
    f.write(rec)
def data(rec, a):
    return struct.unpack_from("<I", rec, a)[0] == 0x80 and rec[a + 9] == 0
def short_vdl(rec, a):
    if data(rec, a):
        assert rec[a + 8] == 1
        return [(a + 0x38, "<Q", lambda v: 1000)]
    return []
def encrypt(rec, a):
    if struct.unpack_from("<I", rec, a)[0] == 0x10:
        return [(a + struct.unpack_from("<H", rec, a + 0x14)[0] + 0x20, "<I", lambda v: v | 0x4000)]
    if data(rec, a):
        return [(a + 0x0C, "<H", lambda v: v | 0x4000)]
    return []
patch(vdl, short_vdl)
patch(enc, encrypt)
PY
blank_boot_code $img
gzip -9 -n -c $img > /out/testvol.gz

# 512-byte clusters: $MFT grows in small fragments while the directories are made.
img=/tmp/testvol512
rm -f $img
dd if=/dev/zero of=$img bs=1M count=2 2>/dev/null
mkntfs -q -c 512 -L testvol512 -F $img
ntfs-3g $img /mnt/t
mkdir /mnt/t/many
i=0; while [ $i -lt 512 ]; do mkdir /mnt/t/many/$i; printf "$i" > /mnt/t/many/$i/f; i=$((i+1)); done
umount /mnt/t
ntfsinfo -i 0 -v $img | sed -n '/Runlist/,/^$/p' | head -20
blank_boot_code $img
gzip -9 -n -c $img > /out/testvol512.gz
