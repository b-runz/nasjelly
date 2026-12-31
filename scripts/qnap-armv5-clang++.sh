#!/bin/sh
# C++ variant of the cross-compile wrapper. ffmpeg's configure derives the C++
# compiler name from --cc by inserting "++" before the suffix; identical flags
# are fine because clang picks the language dialect from the file extension.
set -eu
exec "$(dirname "$0")/qnap-armv5-clang.sh" "$@"