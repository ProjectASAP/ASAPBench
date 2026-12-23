# write_parameters NAME...: prints the named shell variables as JSON, {"script", "parameters"}.
write_parameters() {
    local name separator="" value
    printf '{"script": "%s", "parameters": {' "$(basename "$0")"
    for name in "$@"; do
        value=${!name}
        [[ "$value" =~ ^(0|[1-9][0-9]*)(\.[0-9]+)?$ ]] || value="\"$value\""
        printf '%s"%s": %s' "$separator" "$name" "$value"
        separator=", "
    done
    printf '}}\n'
}
