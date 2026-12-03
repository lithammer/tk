# Serialize self-updates with an installation lock

Each updater locks the persistent `.tk-update.lock` file beside the
executable from the installed-version check through binary and manpage
replacement. Keep the lock path stable across releases so updaters that
started from different binaries still coordinate.

A child process can outlive its updater. Curl can write only inside its
own staging directory, and the staged binary supplies manpage bytes for
the parent to install. Under the lock, later updates can remove abandoned
directories in that staging namespace. Legacy stage files predate the
lock and may still belong to an updater that is running.
