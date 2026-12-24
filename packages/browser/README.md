# trowser_browser

Backend-neutral browser abstractions for trowser.

`settle` decides when a page that has loaded can be read once: work due within `LOOK_AHEAD`
(100 ms) runs until none is left, it changes nothing for a while, or the time is up. A backend
says when its page next has work and whether the last run changed it.
