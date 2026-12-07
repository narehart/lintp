# VHS tape for docs/assets/demo.gif
# Run via `npm run demo:record` (which prepares /tmp/lintp-demo and /tmp/lintp-demo-bin).
Output docs/assets/demo.gif

Set Shell "bash"
Set FontSize 16
Set Width 1120
Set Height 660
Set Padding 20
Set Theme "Catppuccin Mocha"
Set TypingSpeed 45ms
Set Framerate 20

Hide
Type "export PATH=/tmp/lintp-demo-bin:$PATH"
Enter
Type "export PS1='> '"
Enter
Type "cd /tmp/lintp-demo && clear"
Enter
Sleep 300ms
Show

Sleep 400ms
Type "cat lintp.yml"
Enter
Sleep 2200ms

Type "lintp"
Enter
Sleep 3000ms

Type "mv src/components/navBar.tsx src/components/NavBar.tsx"
Enter
Sleep 500ms

Type "mv src/utils/parse_query.ts src/utils/parse-query.ts"
Enter
Sleep 500ms

Type "lintp"
Enter
Sleep 3500ms
