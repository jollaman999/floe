# Privacy

Floe shares one keyboard, mouse and clipboard between your own computers. It
collects no personal information, and nothing of what it handles goes to its
developer or to anyone else. This page says what it handles and where that
goes.

## What goes between your computers

Keys, mouse input, the clipboard (text, pictures, files) and files you drag go
from one of your computers to another one that you paired with it, over your
network. The connection is encrypted. Floe has no account and no server of its
own.

## What goes to the internet

Floe looks for a new version at GitHub
(`api.github.com/repos/jollaman999/floe/releases/latest`), and downloads it
from there when you update. That request carries nothing of what you type or
copy. GitHub sees your IP address, as any website you open does; see
[GitHub's privacy statement](https://docs.github.com/site-policy/privacy-policies/github-general-privacy-statement)
for what it does with that. **Check for updates automatically**, on the
Updates tab of the settings, turns the check off.

Floe has no telemetry, no analytics and no crash reports.

## What stays on your computer

- The settings: the names and addresses of your computers, and the secret
  they are paired with.
- A log of what Floe does, for finding faults: connections, errors and
  timings. What you type and what you copy is not written to it. One thing
  is: the number of a key that Floe cannot pass on to that computer, the
  first time it is pressed.
- Files copied or dragged to this computer, in Floe's folder for received
  files.

`floe uninstall --purge` removes the settings and the received files.

## Contact

Questions: open an issue at <https://github.com/jollaman999/floe/issues>.
