# What a `kernels` job shows of the guest's console (scripts/kernels.sh): the script's own
# lines, panics with the line after them, and libtest's whole "failures:" part, which has
# what each failed test printed. The CI gate quotes that part in the issue it opens.
/^GIONG-|^test result: / { failures = 0 }
/^failures:$/ { failures = 1 }
failures { print; fflush(); next }
/^GIONG-|^soak: |panicked|FAILED/ { print; said = /panicked/; fflush(); next }
said { print; said = 0; fflush() }
