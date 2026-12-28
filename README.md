# xuncode-core

Нативное Rust-ядро для [XunCode](https://github.com/H4F8/XunCode) (Android).

Сейчас пакет один — `xuncode_core`, он собирается как `cdylib` (`libxuncode_core.so`)
и подключается в приложении через JNI (`com.xunkal1.xuncode.NativeTerminal`,
`com.xunkal1.xuncode.NativeCore`). В дальнейшем ядро будет разделено на отдельные
Cargo-пакеты (PTY/терминал, файловые операции и поиск по workspace, архивы,
прокси-релей и Git-синхронизация, встроенный JS-движок для плагинов).

## Что внутри

- `src/pty.rs` — реальный PTY (`posix_openpt` + `fork`/`setsid`/`TIOCSCTTY`),
  неблокирующая передача сырых байтов, инкрементальный UTF-8 декодер,
  `TIOCSWINSZ`/`SIGWINCH`.
- `src/lib.rs` — запуск Alpine через PRoot и `/system/bin/sh`, JNI-точки входа
  для терминала.
- `src/fs_ops.rs` — файловые операции и поиск по glob (`**`, `*`, `?`).
- `src/archive.rs` — распаковка `.tar`, `.tar.gz`/`.tgz`, `.tar.xz`/`.txz`, `.zip`
  с определением формата по magic-байтам, сохранением symlink/прав и защитой от
  path traversal в zip.
- `src/bridge.rs` — JSON-диспетчер `NativeCore.nativeInvoke(method, argsJson)`.

## Сборка и тесты

```bash
cargo test
```

Кросс-сборка `libxuncode_core.so` для Android выполняется в репозитории XunCode
(каталог `mobile_core/` — git submodule на этот репозиторий):

```bash
cargo ndk -t arm64-v8a -o ../android/app/src/main/jniLibs build --release
```
