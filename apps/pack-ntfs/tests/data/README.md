`testvol.gz` and `testvol512.gz`: NTFS volumes made by `make-testvol.sh` (mkntfs,
ntfs-3g, and a patch for what ntfs-3g does not make), gzipped. See the script for what
they hold. The boot program that mkntfs puts into the boot sector and its backup is
blanked, so that no code of ntfs-3g (GPL) is in them.
