# Use one Containment relationship

An Epic or a Ticket can hold Tickets through one Containment relationship
because GitHub can represent only one parent on an issue. Limit nesting to
Epic, Ticket, Ticket so the Store can represent Jira trees and can later
loosen the cap without migrating existing data. A Ticket Container waits on
its held Tickets so selection sends an agent to a workable slice first, and
the wait participates in the same cycle rule as Dependencies.
