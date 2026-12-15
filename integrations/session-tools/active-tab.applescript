if application "Google Chrome" is not running then error "Chrome is not running"
tell application "Google Chrome"
	if (count of windows) = 0 then error "Chrome has no windows"
	set currentTab to active tab of front window
	return (URL of currentTab) & linefeed & (title of currentTab)
end tell
