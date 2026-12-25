export PATH="/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin"
files=("$HOME"/.local/share/quantumark/quantumark-managed-*/device.qm-managed.py(N))
if (( ${#files} == 1 )); then
  file=$files[1]
else
  file=$(/usr/bin/osascript -e 'POSIX path of (choose file with prompt "选择 QuantumArk 下载的设备安装脚本")') || exit 0
  [[ "$file" == */quantumark-*.qm-managed*.py ]] || exit 1
fi
exec python3 -I "$file" --shortcut
