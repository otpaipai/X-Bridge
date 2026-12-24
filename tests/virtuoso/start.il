unless(equal(getShellEnvVar("XB_DISPOSABLE") "layout-test") error("No isolated session\n"))
load(getShellEnvVar("XB_MAIN"))
load(getShellEnvVar("XB_LAYOUT"))
xbStart()
