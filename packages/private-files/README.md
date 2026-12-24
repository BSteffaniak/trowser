# trowser_private_files

Files and directories only their owner can read, for what trowser keeps about its user:
cookies, sessions, profiles, logs and the daemon's socket. On Unix files have mode 0600 and
directories 0700, whatever the umask. Directories that exist already are left as they are.
