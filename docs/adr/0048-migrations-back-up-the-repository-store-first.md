# Back up the Store before an upgrade

An on-open migration changes user-owned data before the caller can inspect
it, and tests cannot cover every value in a real Store. Write one consistent
backup before the first pending migration touches an existing schema,
because ordinary updates can lose data as well as table rebuilds. Refuse the
upgrade if the backup fails so the user keeps the original Store.

After releasing the exclusive locks, print the backup path on stderr even
if a migration failed. Other commands can open the Store while the notice
waits for a slow reader. [Prime](./0020-prime-prints-only-when-store-initialized.md)
skips the notice because it runs in global hooks.
