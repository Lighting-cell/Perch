# Microsoft ConPTY redistributable

These x64 binaries are from Microsoft.Windows.Console.ConPTY 1.25.261109001 on [NuGet](https://www.nuget.org/packages/Microsoft.Windows.Console.ConPTY/1.25.261109001). Both Authenticode signatures verified as Valid on the build host. The package declares the MIT license.

| Installed path relative to Perch | Path inside package | SHA-256 |
|---|---|---|
| `conpty/conpty.dll` | `runtimes/win-x64/native/conpty.dll` | `e971856f89748dc3b458125e9afdd79b5e9574a7c937676116d3cbbd3b71f492` |
| `conpty/x64/OpenConsole.exe` | `build/native/runtimes/x64/OpenConsole.exe` | `b17e48b07ef153b420f0a6e178bacd31fb4c3390e21ae746586213fc0719a775` |

The installer preserves the package's x64 host layout. For a standalone build, copy this directory next to the executable. Perch also supports system ConPTY. Set `PERCH_SYSTEM_CONPTY=1` before starting Perch to select it explicitly.
