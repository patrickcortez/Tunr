# C11 Tunr Plugin Example

Demonstrates building a standalone native Tunr command plugin in pure C11 using `crates/tunr-plugin-sdk/include/tunr_plugin.h`.

## Build

```bash
# Linux / Android (Termux)
cc -std=c11 -Wall -Wextra -Werror -shared -fPIC \
  -I ../../crates/tunr-plugin-sdk/include \
  hello_c.c -o libhello_c.so

# macOS
cc -std=c11 -Wall -Wextra -Werror -dynamiclib -fPIC \
  -I ../../crates/tunr-plugin-sdk/include \
  hello_c.c -o libhello_c.dylib
```

```powershell
# Windows (MSVC Developer Command Prompt)
cl /std:c11 /LD /I ..\..\crates\tunr-plugin-sdk\include hello_c.c /Fe:hello_c.dll
```

## Install & Run

```bash
tunr plugin install ./libhello_c.so
tunr c-hello --name Ada
```
