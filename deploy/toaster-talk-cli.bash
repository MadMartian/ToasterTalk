# Bash completion for toaster-talk-cli. Needs the bash-completion package.
#
# Commands and options come from the CLI's own --help, so they cannot go stale. Rooms,
# members and keys come from the running server; without one, they are not offered.

# Run the CLI being completed, against the socket named on the line if there is one.
_toaster_talk_cli_run() {
    timeout 2 "$cli" "${socket[@]}" "$@" 2>/dev/null </dev/null
}

# Offer each line of standard input that starts with the current word and is not on the
# line already. Never use `compgen -W` for these: it expands its words, and a room may be
# named `$(command)`.
_toaster_talk_cli_offer() {
    local item word quote='' prefix=$cur
    [[ $cur == [\"\']* ]] && quote=${cur:0:1} prefix=${cur:1}
    while IFS= read -r item; do
        [[ -n $item && $item == "$prefix"* ]] || continue
        for word in "${args[@]}"; do
            [[ $word == "$item" ]] && continue 2
        done
        if [[ -z $quote ]]; then
            printf -v item %q "$item"
        elif [[ $item == *[^a-zA-Z0-9_.:-]* ]]; then
            continue # not safe to insert inside an open quote
        fi
        COMPREPLY+=("$item")
    done
    __ltrim_colon_completions "$cur"
}

_toaster_talk_cli_commands() {
    _toaster_talk_cli_run --help |
        awk '/^Commands:/ {on = 1; next} /^$/ {on = 0} on && /^  [a-z]/ {print $1}'
}

_toaster_talk_cli_rooms() {
    _toaster_talk_cli_run lsrm | sed -nE 's/^  ([^ ]+)$/\1/p'
}

_toaster_talk_cli_members() {
    _toaster_talk_cli_run gtrm -- "$1" | sed -nE 's/^    - ([^ ]+)$/\1/p'
}

# Muffin files. With nothing typed and none in this folder, go to where the CLI puts them.
_toaster_talk_cli_muffins() {
    if [[ -z $cur && -d $muffin_dir ]] && ! compgen -G '*.mfn' >/dev/null; then
        printf -v 'COMPREPLY[0]' %q/ "$muffin_dir"
        compopt -o nospace
    else
        _filedir mfn
    fi
}

_toaster_talk_cli() {
    local cur prev words cword split
    _init_completion -s -n : || return

    local cli=${1/#\~/$HOME} command='' muffin_dir=$HOME/.toaster-talk/muffins
    local -a socket=() args=()
    local i word value ids=''

    # Read the line up to the cursor: the command, its arguments, and the global options.
    for ((i = 1; i < cword; i++)); do
        word=${words[i]}
        case $word in
            --socket | --muffin-dir | --ttl | --from | --desc | --file)
                ((++i < cword)) || break
                value=${words[i]}
                ;;
            --*=*)
                value=${word#*=}
                word=${word%%=*}
                ;;
            --id) ids=1 && continue ;;
            -?*) ids='' && continue ;;
            *)
                word=${word#[\"\']} word=${word%[\"\']}
                if [[ -z $command ]]; then command=$word; else args+=("$word"); fi
                continue
                ;;
        esac
        value=${value#[\"\']} value=${value%[\"\']} value=${value/#\~/$HOME}
        case $word in
            --socket) socket=(--socket "$value") ;;
            --muffin-dir) muffin_dir=$value ;;
        esac
    done

    case $prev in
        --socket) _filedir; return ;;
        --muffin-dir) _filedir -d; return ;;
        --ttl | --from | --desc | --file) return ;;
    esac
    $split && return

    if [[ $cur == -* ]]; then
        # `bake` lists --desc, but a room muffin cannot have a description.
        _toaster_talk_cli_offer < <(
            _toaster_talk_cli_run ${command:+"$command"} --help |
                sed -nE 's/^ +(-[a-zA-Z], )?(--[a-z-]+).*/\2/p' |
                if [[ $command == bake ]]; then grep -vx -- --desc; else cat; fi
        )
        return
    fi

    case $command in
        '') _toaster_talk_cli_offer < <(_toaster_talk_cli_commands) ;;
        help) ((${#args[@]})) || _toaster_talk_cli_offer < <(_toaster_talk_cli_commands) ;;
        refrm | delrm | kckall) _toaster_talk_cli_offer < <(_toaster_talk_cli_rooms) ;;
        gtrm | bake | lsburnt)
            ((${#args[@]})) || _toaster_talk_cli_offer < <(_toaster_talk_cli_rooms)
            ;;
        kckm | addmb)
            if ((${#args[@]})); then
                _toaster_talk_cli_offer < <(_toaster_talk_cli_members "${args[0]}")
            else
                _toaster_talk_cli_offer < <(_toaster_talk_cli_rooms)
            fi
            ;;
        inspect) ((${#args[@]})) || _toaster_talk_cli_muffins ;;
        burn) _toaster_talk_cli_muffins ;;
        unburn)
            if [[ $ids ]]; then
                _toaster_talk_cli_offer < <(
                    _toaster_talk_cli_run lsburnt | sed -nE 's/^ +Fingerprint: +([0-9a-f]+)$/\1/p'
                )
            else
                _toaster_talk_cli_muffins
            fi
            ;;
        delkey)
            # Only a key that no longer signs can be removed.
            ((${#args[@]})) || _toaster_talk_cli_offer < <(
                _toaster_talk_cli_run lskey |
                    awk '/^Key / {id = $2} /^  Role:/ && !/signs new muffins/ {print id}'
            )
            ;;
    esac
} && complete -F _toaster_talk_cli toaster-talk-cli
