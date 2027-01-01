# Dynamic Debugging

Dynamic debugging is built into the kernel.
It lets you control individual `ostd::debug!` and
`ostd::log!(Level::Debug, ...)` calls at runtime.

## Which messages are printed?

- The compile-time maximum takes precedence.
  A rule cannot restore a call removed at compile time.
- For each registered debug call, the last matching rule wins.
  `+p` enables the call even at global `info` or `error` level.
  `-p` skips the call and its format arguments even at global `debug` level.
- Before initialization or when no rule matches, the global log level applies.
  Changing it with `ostd::log::try_set_max_level()` preserves explicit rules.
- Other log levels and messages forwarded from the `log` crate follow global filtering.
  `ostd::log_enabled!` also checks the global threshold only,
  so using it to guard a debug call can prevent `+p` from taking effect.

## Reading and writing rules

Root can read `/proc/sys/kernel/dynamic_debug` to inspect rules and call sites.
Each readable handle retains a snapshot for consistent partial reads.
Reopen it to observe subsequent updates.
The file is created with mode `0600`.

```sh
cat /proc/sys/kernel/dynamic_debug
echo 'file */syscall/getpid.rs +p' > /proc/sys/kernel/dynamic_debug
echo 'module aster_core::net* -p' > /proc/sys/kernel/dynamic_debug
echo 'func *::sys_getpid +p' > /proc/sys/kernel/dynamic_debug
echo 'func "<module::Type as module::Trait>::method" +p' > /proc/sys/kernel/dynamic_debug
echo 'file */syscall/getpid.rs line 8-12 +p' > /proc/sys/kernel/dynamic_debug
echo 'delete 1' > /proc/sys/kernel/dynamic_debug
echo clear > /proc/sys/kernel/dynamic_debug
```

Combine `file`, `module` and `func` in any order, using each at most once.
Use `line` only with `file`, in either order.
Every supplied selector must match.
String selectors support `*` for any sequence of bytes and `?` for one byte,
and match the entire value shown in the snapshot.
Line selectors accept a positive source line or an inclusive range.
Bare `+p` and `-p` select all registered calls.
Deleting a rule or clearing all rules recomputes the effective states.

A write can contain multiple commands separated by newlines or semicolons outside double quotes.
Selector values can be unquoted unless they contain whitespace, a semicolon or a double quote.
In those cases, enclose the entire value in double quotes.
Keep selector names and actions unquoted.
Within quotes, `\"`, `\\`, `\n`, `\r` and `\t` represent a quote, backslash, newline, carriage return and tab.
Other backslash sequences retain the backslash.
Unquoted backslashes are literal.
Unterminated quotes and trailing escapes inside quotes reject the entire write.
Displayed rules use normalized, replayable quoting and escaping.
The whole write is validated before its rules are committed.
Requests are limited to 4096 bytes and 1024 active rules.
Writes must begin at file offset zero.
Invalid input returns `EINVAL`, missing rule IDs return `ENOENT`, and size or
rule limits return `E2BIG`.
