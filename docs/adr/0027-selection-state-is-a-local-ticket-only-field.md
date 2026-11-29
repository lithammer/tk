# Keep Selection State local to Tickets

Selection State records whether this Repository Store accepts a Ticket for
automatic selection, independently of its Lifecycle, Work State, or
Priority. A parked Ticket can still be open and urgent, so encoding intake
in status or rank loses information and publishing it would let one Store
make a claim about shared workflow. An active Ticket must be accepted, a row
invariant the Store enforces for every writer.
