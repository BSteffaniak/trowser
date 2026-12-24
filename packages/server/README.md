# trowser_server

Daemon runtime for trowser.

`Request::Settle` runs a native tab's timers and animation frames until its page has settled
(`trowser_browser::settle`), for clients that read it once; closing the tab or stopping the
daemon ends the wait. Navigations those timers ask for (`location.href = ...`) are not followed:
they wait for the tab's next visual request. Chromium tabs answer `Unsupported`.
