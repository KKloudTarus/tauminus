# SPDX-FileCopyrightText: 2026 Tauminus contributors
# SPDX-License-Identifier: GPL-3.0-or-later

# Reads the user's .zshrc, then marks each prompt and command (OSC 133) and
# reports the folder (OSC 7), which the app's command blocks read. See
# zshenv.zsh.

if (( ${+__tauminus_user_zdotdir} )); then ZDOTDIR=$__tauminus_user_zdotdir; else unset ZDOTDIR; fi
# A system file read meanwhile (macOS /etc/zshrc) may have put the history
# file under ZDOTDIR, which was this folder.
if [[ ${HISTFILE-} == "$__tauminus_zdotdir"/* ]]; then HISTFILE=${ZDOTDIR:-$HOME}/${HISTFILE:t}; fi
[[ -r ${ZDOTDIR:-$HOME}/.zshrc ]] && builtin source "${ZDOTDIR:-$HOME}/.zshrc"
if (( ${+ZDOTDIR} )); then __tauminus_user_zdotdir=$ZDOTDIR; else unset __tauminus_user_zdotdir; fi

if [[ -o interactive && -z ${__tauminus_marks-} ]]; then
    typeset -g __tauminus_marks=1 __tauminus_ran= __tauminus_status=0

    # file://host/path, each byte outside a safe set percent-encoded. On
    # Windows (MSYS2, Cygwin) the folder goes by its Windows name, asked of
    # cygpath once per folder; one with none is not reported.
    __tauminus_folder() {
        emulate -L zsh
        setopt extendedglob
        unsetopt multibyte
        local folder=$PWD
        if [[ $OSTYPE == (msys|cygwin)* ]]; then
            if [[ $PWD != "${__tauminus_pwd-}" ]]; then
                typeset -g __tauminus_pwd=$PWD
                typeset -g __tauminus_win=$(cygpath -m -- "$PWD" 2>/dev/null)
            fi
            [[ $__tauminus_win == [A-Za-z]:/* ]] || return 0
            folder=/$__tauminus_win
        fi
        printf '\e]7;file://%s%s\a' "$HOST" \
            "${folder//(#m)[^-\/._~:A-Za-z0-9]/%${(l:2::0:)$(( [##16] #MATCH ))}}"
    }

    # First of the precmd hooks: keeps the command's status. zsh gives each
    # hook the command's $? itself, so a status returned here would only
    # fire a user's ZERR trap again, or end a shell under err_exit.
    __tauminus_save() {
        __tauminus_status=$?
    }

    # Last of the precmd hooks, after a theme has set PS1: ends the command,
    # reports the folder, and marks where the prompt and the input start.
    __tauminus_prompt() {
        if [[ -n $__tauminus_ran ]]; then
            printf '\e]133;D;%s\a' "$__tauminus_status"
            __tauminus_ran=
        fi
        __tauminus_folder
        if [[ $PS1 != *$'%{\e]133;B\a%}' ]]; then
            PS1=$'%{\e]133;A\a%}'$PS1$'%{\e]133;B\a%}'
        fi
    }

    __tauminus_start() {
        __tauminus_ran=1
        printf '\e]133;C\a'
    }

    # The shell's name, for the app's completions.
    printf '\e]1337;ShellIntegrationVersion=1;shell=zsh\a'

    # Kept to this shell: a shell started from it would inherit the marks.
    typeset +x PS1

    precmd_functions=(__tauminus_save ${precmd_functions[@]:+"${precmd_functions[@]}"} __tauminus_prompt)
    preexec_functions+=(__tauminus_start)
fi

if [[ -o login ]]; then
    ZDOTDIR=$__tauminus_zdotdir
else
    # A shell that is not a login shell reads no other file.
    unset __tauminus_zdotdir __tauminus_user_zdotdir
fi
