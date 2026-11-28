# Keep scenario subprocesses real

CLI scenarios cross the process boundary against real Git in an isolated
Repository Store, while unit tests inject subprocess results at the runner
seam to exercise delivery and error handling. That gives scenarios hermetic
command-level evidence without relying on live credentials or adding a
runtime hook that can change which process the shipped binary runs.
