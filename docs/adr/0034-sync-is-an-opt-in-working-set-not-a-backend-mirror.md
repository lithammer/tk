# Sync an opt-in working set

A shared Backend can hold far more work than the user chooses to track in
tk, and mirroring it would fill the Repository Store and selection queue
with unchosen work. Adopt brings existing objects in, Promotion binds Local
Items, and Backend Pull refreshes the exact set of open Items with a Backend
identity without discovering new work. A failed key read blocks the batch
because invisibility does not prove deletion, and Detach lets the user
remove that Binding while retaining the Item.
