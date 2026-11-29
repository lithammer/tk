# Capture relationships from the resulting Binding graph

Promotion captures Dependencies and Containment that its resulting Backend
Bindings can represent, so relationships have the same effect whether they
were set before or after Promotion. Capture the intent before creating
objects so a crash cannot lose work still owed to the Backend. Refuse a
resulting Backend-bound Blocked Item with a Local Blocking Item because it
would expose an incomplete readiness constraint, and keep mixed-Origin
Containment local because the missing information is grouping.
