#!/bin/sh
# Run as a desktop user. The package and the data directory are isolated.
set -eu
test "$(id -u)" != 0
root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT
export XDG_DATA_HOME="$root/local data"
dir="$XDG_DATA_HOME/updating-universe/bin"
app="$dir/UpdatingUniverse-linux"
wrapper="$root/updating-universe"
sed "s|/usr/lib/updating-universe/UpdatingUniverse-linux|$root/package|" \
    "$(dirname "$0")/updating-universe" > "$wrapper"
chmod 700 "$wrapper"
cat > "$root/package" <<'EOF'
#!/bin/sh
echo "packaged:$*"
EOF
test "$("$wrapper" first)" = "packaged:first"
test "$(stat -c %a "$app")" = 700
printf 'preferences\n' > "$dir/settings"
printf '#!/bin/sh\necho updated\n' > "$app"
test "$("$wrapper")" = updated
printf '#!/bin/sh\nexit 43\n' > "$app"
cp "$app" "$root/broken"
status=0
"$wrapper" || status=$?
test "$status" = 43
test "$("$wrapper" --repair 'two words')" = "packaged:two words"
test "$("$wrapper" --repair)" = "packaged:"
set -- "$dir"/.recovery.*/UpdatingUniverse-linux
test "$#" = 1
cmp "$root/broken" "$1"
cmp "$app" "$root/package"
test "$(cat "$dir/settings")" = preferences
chmod 600 "$app"
if "$wrapper" 2>/dev/null; then exit 1; fi
test "$("$wrapper" --repair)" = "packaged:"
mv "$app" "$root/target"
ln -s "$root/target" "$app"
if "$wrapper" --repair 2>/dev/null; then exit 1; fi
test -L "$app"
cmp "$root/target" "$root/package"
