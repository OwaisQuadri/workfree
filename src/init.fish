function wf
    set -l is_changing_dir 0
    switch "$argv[1]"
        case open close
            set is_changing_dir 1
        case new
            if contains -- -o $argv; or contains -- --open $argv
                set is_changing_dir 1
            end
    end
    if test $is_changing_dir -eq 0
        command wf $argv
        return
    end
    set -l out (command wf $argv)
    or return
    if test -n "$out" -a -d "$out"
        builtin cd -- "$out"
    else if test -n "$out"
        printf '%s\n' $out
    end
end
