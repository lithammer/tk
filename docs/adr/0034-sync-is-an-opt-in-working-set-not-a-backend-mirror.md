# Sync an opt-in working set

A shared Backend can hold far more work than the user chooses to track in
tk, and mirroring it would fill the Repository Store and selection queue
with unchosen work. Adopt brings existing objects in, Promotion binds Local
Items, and Backend Pull refreshes bound Items with an open Lifecycle.

Pull can import a Backend close while an unresolved edit protects the Item's
title or body. When the user skips that edit, record a pending refresh in the
same transaction. If the Item is done, the next Pull checks its own Binding
and reads its title and body. Those fields suffice even if a parent has
moved or the Backend lacks Priority evidence. Any remaining unresolved edit
still protects the field it changes.

A failed key read still blocks the whole batch because it leaves the Backend
object's state unknown. A failed read or merge leaves the refresh pending for
the next sync. A successful merge or Detach clears it. The Store upgrade
leaves old skipped Mutations as history because the Mutation Log cannot tell
which Items still have stale content.
