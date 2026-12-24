#!/bin/sh
# Run from the repository root after building the release binary.
set -eu
label=ai.conol.penatia.agent
plist="$HOME/Library/LaunchAgents/$label.plist"
bin="$HOME/.local/bin/penatia-agent"
domain="gui/$(id -u)"
mkdir -p "$HOME/.local/bin" "$HOME/Library/LaunchAgents" "$HOME/Library/Logs"
install -m 755 target/release/penatia-agent "$bin.new"
mv "$bin.new" "$bin"
plutil -create xml1 "$plist.new"
plutil -insert Label -string "$label" "$plist.new"
plutil -insert ProgramArguments -array "$plist.new"
plutil -insert ProgramArguments.0 -string "$bin" "$plist.new"
plutil -insert KeepAlive -bool true "$plist.new"
plutil -insert RunAtLoad -bool true "$plist.new"
plutil -insert ThrottleInterval -integer 10 "$plist.new"
plutil -insert StandardErrorPath -string "$HOME/Library/Logs/penatia-agent.log" "$plist.new"
plutil -lint "$plist.new"
if launchctl print "$domain/$label" >/dev/null 2>&1; then
    launchctl bootout "$domain/$label"
fi
mv "$plist.new" "$plist"
launchctl bootstrap "$domain" "$plist"
