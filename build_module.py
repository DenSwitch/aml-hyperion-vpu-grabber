import zipfile
import os

BASE_DIR = os.path.dirname(os.path.abspath(__file__))
out_zip = os.path.join(BASE_DIR, "aml-hyperion-vpu-grabber-v1.0.0.zip")
bin_path = os.path.join(BASE_DIR, "aml_hyperion")

files = {
    "META-INF/com/google/android/update-binary": (
        0o755,
        b"#!/sbin/sh\n"
        b"umask 022\n"
        b"OUTFD=$2\n"
        b"ZIPFILE=$3\n"
        b"ui_print() {\n"
        b"  if [ -n \"$OUTFD\" ]; then\n"
        b"    echo \"ui_print $1\" >&$OUTFD\n"
        b"    echo \"ui_print\" >&$OUTFD\n"
        b"  else\n"
        b"    echo \"$1\"\n"
        b"  fi\n"
        b"}\n"
        b"mount /data 2>/dev/null\n"
        b"if [ -f /data/adb/magisk/util_functions.sh ]; then\n"
        b"  . /data/adb/magisk/util_functions.sh\n"
        b"  install_module\n"
        b"  exit 0\n"
        b"fi\n"
        b"# Fallback for pre-rooted firmware (e.g. Slimbox TV) without util_functions.sh\n"
        b"MODPATH=/data/adb/modules/aml_hyperion_grabber\n"
        b"killall aml_hyperion 2>/dev/null\n"
        b"rm -f \"$MODPATH/bin/aml_hyperion\" 2>/dev/null\n"
        b"mkdir -p \"$MODPATH\"\n"
        b"unzip -o \"$ZIPFILE\" -x 'META-INF/*' -d \"$MODPATH\" >&2\n"
        b"chmod 0755 \"$MODPATH/bin/aml_hyperion\" \"$MODPATH/service.sh\" \"$MODPATH/uninstall.sh\"\n"
        b"ui_print \"- Amlogic VPU Hyperion Grabber installed to $MODPATH\"\n"
        b"ui_print \"- Web UI after boot: http://<TV_IP>:19401/\"\n"
        b"exit 0\n",
    ),
    "META-INF/com/google/android/updater-script": (
        0o644,
        b"#MAGISK\n",
    ),
    "module.prop": (
        0o644,
        "id=aml_hyperion_grabber\n"
        "name=Amlogic VPU Hyperion Grabber\n"
        "version=v1.0.0\n"
        "versionCode=100\n"
        "author=DenSwitch\n"
        "description=Hardware VPU (vdin1/amlvideo2) zero-lag 4K60 grabber for Hyperion with Web UI (:19401)\n".encode("utf-8"),
    ),
    "customize.sh": (
        0o755,
        b"SKIPUNZIP=0\n"
        b"set_perm_recursive \"$MODPATH\" 0 0 0755 0644\n"
        b"set_perm \"$MODPATH/bin/aml_hyperion\" 0 0 0755\n"
        b"set_perm \"$MODPATH/service.sh\" 0 0 0755\n"
        b"set_perm \"$MODPATH/uninstall.sh\" 0 0 0755\n"
        b"ui_print \"- Amlogic VPU Hyperion Grabber installed\"\n"
        b"ui_print \"- Web UI after boot: http://<TV_IP>:19401/\"\n",
    ),
    "service.sh": (
        0o755,
        b"#!/system/bin/sh\n"
        b"MODDIR=${0%/*}\n"
        b"CONF=/data/adb/aml_hyperion.conf\n"
        b"\n"
        b"while [ \"$(getprop sys.boot_completed)\" != \"1\" ]; do\n"
        b"    sleep 1\n"
        b"done\n"
        b"\n"
        b"i=0\n"
        b"while [ ! -e /dev/video12 ] && [ $i -lt 30 ]; do\n"
        b"    sleep 1\n"
        b"    i=$((i + 1))\n"
        b"done\n"
        b"sleep 2\n"
        b"\n"
        b"[ -f \"$MODDIR/disable\" ] && exit 0\n"
        b"# Move eth0 IRQ off CPU0 (to CPU3) to reduce packet loss during 4K60 video playback\n"
        b"ETH_IRQ=$(grep -m1 eth0 /proc/interrupts 2>/dev/null | cut -d: -f1 | tr -d ' ')\n"
        b"[ -n \"$ETH_IRQ\" ] && [ -w \"/proc/irq/$ETH_IRQ/smp_affinity\" ] && echo 8 > \"/proc/irq/$ETH_IRQ/smp_affinity\" 2>/dev/null\n"
        b"chmod 0666 /dev/video12 2>/dev/null\n"
        b"killall aml_hyperion 2>/dev/null\n"
        b"nice -n 10 \"$MODDIR/bin/aml_hyperion\" --config \"$CONF\" --web-port 19401 >/dev/null 2>&1 </dev/null &\n",
    ),
    "uninstall.sh": (
        0o755,
        b"#!/system/bin/sh\n"
        b"killall aml_hyperion 2>/dev/null\n",
    ),
}

with zipfile.ZipFile(out_zip, "w", compression=zipfile.ZIP_DEFLATED) as zf:
    for rel_path, (mode, data) in files.items():
        zi = zipfile.ZipInfo(rel_path)
        zi.create_system = 3  # Unix
        zi.external_attr = (0o100000 | mode) << 16
        zi.compress_type = zipfile.ZIP_DEFLATED
        zf.writestr(zi, data)

    with open(bin_path, "rb") as bf:
        bin_data = bf.read()
    zi = zipfile.ZipInfo("bin/aml_hyperion")
    zi.create_system = 3
    zi.external_attr = (0o100755) << 16
    zi.compress_type = zipfile.ZIP_DEFLATED
    zf.writestr(zi, bin_data)

print("Built:", out_zip, "size:", os.path.getsize(out_zip))
