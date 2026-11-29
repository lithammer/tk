# Split Work State from Lifecycle

A Backend can close an Item while this Repository Store is working it, and a
local Start or Stop says nothing about the Backend’s Lifecycle. Store the
two facts separately, derive the displayed Item Status, and clear Work State
when the Item closes so closure ends local work. Shared Lifecycle can then
refresh while the Store keeps authority over its own Work State.
