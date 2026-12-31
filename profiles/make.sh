#!/usr/bin/env bash
# Writes profiles/<version>-<arch>.btf: the type layouts of the kernel Virtax gives its oci machines.
# That kernel is built without type information, so it is made here from the same source and the configuration
# Virtax publishes for it (guest/linux/configs). Nothing is compiled but one small object.
#   profiles/make.sh VIRTAX_SOURCE WORK_DIR        on a machine of the wanted architecture
# Needs: gcc make flex bison bc libssl-dev libelf-dev pahole xz-utils curl
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd); virtax=$1; work=$2; mkdir -p "$work"
version=$(sed -n 's/^version=//p' "$virtax/guest/linux/build"); sum=$(sed -n 's/^sha256=//p' "$virtax/guest/linux/build")
case $(uname -m) in x86_64) arch=x86-64 ;; aarch64) arch=arm64 ;; esac
cd "$work"
[ -f linux-$version.tar.xz ] || curl -fsSLO https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-$version.tar.xz
echo "$sum  linux-$version.tar.xz" | sha256sum --check --quiet
[ -d linux-$version ] || tar xf linux-$version.tar.xz
cd linux-$version
cp "$virtax/guest/linux/configs/$version/$arch.config" .config
make -s olddefconfig
diff <(grep -v '^#' "$virtax/guest/linux/configs/$version/$arch.config" | sort) <(grep -v '^#' .config | sort) > ../config.diff || true
make -s -j"$(nproc)" prepare
cp "$here/types.c" kernel/cold_read_types.c
make -s KCFLAGS="-g -gdwarf-5 -fno-eliminate-unused-debug-types" kernel/cold_read_types.o
pahole -J --btf_encode_detached="$here/$version-$arch.btf" kernel/cold_read_types.o
ls -la "$here/$version-$arch.btf"; echo "options that differ from Virtax's: $(grep -c '^[<>]' ../config.diff || true)"; cat ../config.diff
