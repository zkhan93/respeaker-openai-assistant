#!/usr/bin/env bash
# The kvm_switch command's script, for desk.json — a template to fill in.
#
# Every computer on the desk hears "switch the keyboard and mouse to linux"
# and gets the same command, so this one script, copied to each machine,
# decides what *this* machine does with it. Raneen passes everything in the
# environment (AD-26) — never on the command line, so a spoken word can never
# become shell syntax:
#
#   RANEEN_COMMAND  kvm_switch
#   RANEEN_TARGET   linux | mac                       (the "target" slot)
#   RANEEN_DEVICES  keyboard,mouse,right_monitor      (a list slot, comma-joined)
#   RANEEN_MACHINE  this computer's name (Raneen › Commands; default hostname)
#   RANEEN_TEXT     what was said, for logging
#   RANEEN_SLOTS    all slots as JSON
#
# Install: copy to ~/.config/raneen/scripts/kvm-switch.sh, chmod +x, and set
# THIS below on each machine (or name the machines in Raneen to match).
set -euo pipefail

# Which target value means this machine. "linux" on the tower, "mac" on the
# MacBook — the names the commands file gives the target slot.
THIS="${RANEEN_KVM_SELF:-linux}"

if [ "$RANEEN_TARGET" = "$THIS" ]; then
  # The devices are coming here. Usually nothing to do: the machine that has
  # them gives them away. Exit quietly so it is not reported as a failure.
  exit 0
fi

# The devices are going elsewhere. Do it for each one named.
IFS=',' read -r -a devices <<< "$RANEEN_DEVICES"
for device in "${devices[@]}"; do
  case "$device" in
    keyboard|mouse)
      # A USB switch or a software KVM. Examples, pick yours:
      #   deskflow / input-leap: point the server at "$RANEEN_TARGET"
      #   a USB switch with a serial or HID control: send its "port N" command
      echo "would move $device to $RANEEN_TARGET"
      ;;
    left_monitor|right_monitor)
      # A monitor's input, over DDC/CI. On Linux:
      #   ddcutil --display 2 setvcp 60 0x0f    # 0x0f = DisplayPort 1, 0x11 = HDMI 1
      # On a Mac (Apple Silicon): m1ddc display 2 set input 15
      echo "would switch $device to $RANEEN_TARGET"
      ;;
  esac
done

# Shown in the notification area, so a test run is visible.
command -v notify-send >/dev/null && \
  notify-send "Raneen" "$RANEEN_DEVICES → $RANEEN_TARGET" || true
