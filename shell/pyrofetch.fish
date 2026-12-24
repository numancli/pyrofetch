# Pyrofetch for fish: copy to ~/.config/fish/conf.d/, delete the file to undo.
if status is-interactive
    function ff --wraps=pyrofetch --description 'animated fastfetch: ff, ff live, ff still'
        if type -q pyrofetch
            pyrofetch $argv
        else
            command fastfetch $argv
        end
    end
    complete -c pyrofetch -f -n __fish_is_first_arg -a live -d 'keep burning, with live stats'
    complete -c pyrofetch -f -n __fish_is_first_arg -a still -d 'finished picture, no animation'
end
