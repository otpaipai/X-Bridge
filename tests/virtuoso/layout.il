; For the disposable graphical process in site.py only. No save or design edits.
procedure(xbValid()
  let((cv)
    cv = geGetWindowCellView(xbWindow)
    unless(xbTarget(cv xbLib xbCell) && xbHasArea(cv)
      error("Layout or read mode changed\n"))
    cv
  )
)

procedure(xbSelectionState(cv)
  let((sel tiles central)
    sel = geGetSelectedSet(cv)
    tiles = setof(inst cv~>instances inst~>libName == xbLib &&
                  inst~>cellName == "XBridgeTile" && inst~>viewName == "layout")
    central = setof(inst tiles inst~>name == "B2_3")
    unless(length(tiles) == 48 && length(central) == 1 error("Unexpected array\n"))
    fprintf(xbEvents " %d %d %d" length(sel)
      length(setof(item sel member(item tiles)))
      if(member(car(central) sel) then 1 else 0))
  )
)

procedure(xbObserve(label)
  let((box lo hi cv)
    cv = xbValid()
    box = hiGetViewBBox(xbWindow)
    lo = lowerLeft(box)
    hi = upperRight(box)
    fprintf(xbEvents "VIEW %s %.12g %.12g %.12g %.12g %d %d %s %g %d"
      label xCoord(lo) yCoord(lo) xCoord(hi) yCoord(hi)
      if(leIsLayerVisible(xbLayer) then 1 else 0)
      xbWindow->stopLevel
      if(xbWindow->displayResolution == "Very High" then "VeryHigh"
        else xbWindow->displayResolution)
      xbWindow->filterSize
      if(xbWindow->displayPRHighestResolution then 1 else 0))
    when(xbSelection xbSelectionState(cv))
    fprintf(xbEvents "\n")
    drain(xbEvents)
  )
)

; Assign the live window only. The numeric filter changes after the
; resolution property, so wait for the effective value before acknowledging.
procedure(xbSetResolution(full)
  xbWindow->displayResolution = if(full then "Very High" else "Medium")
  xbWindow->displayPRHighestResolution = full
  hiRedraw(xbWindow)
)

procedure(xbWaitResolution(label remaining)
  let((full)
    full = label != "medium"
    xbValid()
    if(xbWindow->displayResolution == if(full then "Very High" else "Medium") &&
       xbWindow->filterSize == if(full then 0.0 else 6.0) &&
       equal(xbWindow->displayPRHighestResolution full) then
      if(label == "startup" then
        xbAction("fit")
        fprintf(xbEvents "READY\n")
        drain(xbEvents)
      else
        xbObserve(label))
    else
      unless(remaining > 0 error("Display resolution did not take effect\n"))
      hiRegTimer(sprintf(nil "xbWaitResolution(\"%s\" %d)" label remaining-1) 1))
  )
)

procedure(xbSelectTiles(cv label)
  let((tile rest)
    unless(xbSelection && xbCell == "XBridgeStress" error("Not the array fixture\n"))
    tile = car(setof(obj cv~>instances obj~>name == "B2_3"))
    unless(tile && tile~>cellName == "XBridgeTile" error("Missing center tile\n"))
    case(label
      ("pick"
        unless(null(geGetSelectedSet(cv)) error("Existing selection\n"))
        geSelectFig(tile))
      ("extend"
        rest = setof(obj cv~>instances obj != tile && obj~>cellName == "XBridgeTile")
        unless(length(rest) == 47 error("Incorrect instance list\n"))
        geSelectFigs(rest))
      ("clear"
        geDeselectAllFig(cv)
        null(geGetSelectedSet(cv)))
      (t nil))
  )
)

procedure(xbAction(label)
  let((cv box lo hi dx dy cx cy ok)
    cv = xbValid()
    unless(eq(hiGetCurrentWindow() xbWindow) error("Inactive target\n"))
    box = hiGetViewBBox(xbWindow)
    lo = lowerLeft(box)
    hi = upperRight(box)
    cx = (xCoord(lo) + xCoord(hi)) / 2.0
    cy = (yCoord(lo) + yCoord(hi)) / 2.0
    dx = (xCoord(hi) - xCoord(lo)) / 16.0
    dy = (yCoord(hi) - yCoord(lo)) / 16.0
    ok = case(label
      ("right" hiPan(xbWindow list(cx+dx cy)))
      ("left"  hiPan(xbWindow list(cx-dx cy)))
      ("up"    hiPan(xbWindow list(cx cy+dy)))
      ("down"  hiPan(xbWindow list(cx cy-dy)))
      ("in"    hiZoomRelativeScale(xbWindow 1.25))
      ("out"   hiZoomRelativeScale(xbWindow 0.8))
      ("fit"   hiZoomIn(xbWindow cv~>bBox))
      ; A 28 x 16 user-unit box in tile B2_3 of the generated workload.
      ("detail" xbCell == "XBridgeStress" && hiZoomIn(xbWindow list(245:126 273:142)))
      ("expand" equal(leSetStopLevelToMaxHierDepth(xbWindow) 31))
      ("collapse" equal(leSetStopLevelToEditLevel(xbWindow) 0))
      ("medium" xbSetResolution(nil))
      ("maximum" xbSetResolution(t))
      ("toggle"
        leSetLayerVisible(xbLayer !leIsLayerVisible(xbLayer))
        hiRedraw(xbWindow))
      ("pick" xbSelectTiles(cv label))
      ("extend" xbSelectTiles(cv label))
      ("clear" xbSelectTiles(cv label))
      ("refresh" hiRedraw(xbWindow))
      (t nil))
    unless(ok error("Viewport action failed\n"))
    if(member(label list("medium" "maximum")) then
      xbWaitResolution(label 45)
    else
      xbObserve(label))
  )
)

procedure(xbBind(key label)
  xbSavedKeys = cons(list(key hiGetBindKey("Layout" key)) xbSavedKeys)
  unless(hiSetBindKey("Layout" key sprintf(nil "xbAction(\"%s\")" label))
    error("Test binding unavailable %s\n" key))
)

procedure(xbReady()
  hiRaiseWindow(xbWindow)
  hiSetCurrentWindow(xbWindow)
  ; Deliberately arrive in the initial overview. The client's real Shift+F
  ; must expand the hierarchy before any measurements begin.
  xbBind("Shift<Key>f" "expand")
  xbBind("Ctrl<Key>f" "collapse")
  xbBind("<Key>Right" "right")
  xbBind("<Key>Left" "left")
  xbBind("<Key>Up" "up")
  xbBind("<Key>Down" "down")
  xbBind("<Btn4Down>" "in")
  xbBind("<Btn5Down>" "out")
  ; Optional high-rate control for the same commands via discrete keys.
  ; Test wheel callbacks separately, including the unfenced rapid case.
  xbBind("<Key>F2" "in")
  xbBind("<Key>F3" "out")
  xbBind("<Key>f" "fit")
  xbBind("<Key>F5" "medium")
  xbBind("<Key>F6" "maximum")
  when(xbCell == "XBridgeStress" xbBind("<Key>F8" "detail"))
  ; Keep the factory F9 resolution shortcut intact.
  xbBind("<Key>F7" "toggle")
  xbBind("<Key>F10" "refresh")
  when(xbSelection
    xbBind("<Key>j" "pick")
    xbBind("<Key>k" "extend")
    xbBind("<Key>h" "clear"))
  xbSetResolution(t)
  xbWaitResolution("startup" 45)
)

; Observe a managed top-level window from X11 before making any synchronous
; MPS selection query. The manager must not be launched in the replay body.
procedure(xbManagerRead()
  let((actual)
    unless(isFile(getShellEnvVar("XB_STOP"))
      actual = ddsGetLibManLCV()
      if(equal(actual xbLCV) then
        xbLCV = actual
        fprintf(xbEvents "MANAGER_SELECTED\n")
        drain(xbEvents)
        hiRegTimer("xbOpen()" 5)
      else
        fprintf(xbEvents "MANAGER_MISMATCH\n")
        drain(xbEvents)))
  )
)

procedure(xbWaitManager(remaining)
  unless(isFile(getShellEnvVar("XB_STOP"))
    cond(
      ((remaining <= 0)
        fprintf(xbEvents "MANAGER_TIMEOUT\n")
        drain(xbEvents))
      ((isFile(getShellEnvVar("XB_MANAGER_SEEN")) &&
        ddsSetLibManLCV(xbLib xbCell "layout"))
        hiRegTimer("xbManagerRead()" 5))
      (t hiRegTimer(sprintf(nil "xbWaitManager(%d)" remaining-1) 5))))
)

procedure(xbStartManager()
  unless(isFile(getShellEnvVar("XB_STOP"))
    fprintf(xbEvents "MANAGER_REQUESTED\n")
    drain(xbEvents)
    if(ddsOpenLibManager() then
      fprintf(xbEvents "MANAGER_STARTED\n")
      drain(xbEvents)
      hiRegTimer("xbWaitManager(80)" 5)
    else
      fprintf(xbEvents "MANAGER_FAILED\n")
      drain(xbEvents)))
)

procedure(xbOpen()
  xbPriorWindows = hiGetWindowList()
  xbWindow = deOpenCellView(car(xbLCV) cadr(xbLCV) caddr(xbLCV) "maskLayout" nil "r")
  unless(xbWindow error("Cannot open graphical layout\n"))
  xbValid()
  fprintf(xbEvents "READONLY\n")
  drain(xbEvents)
  hiResizeWindow(xbWindow list(10:45 1260:740))
  hiRegTimer("xbReady()" 15)
)

procedure(xbCloseTestWindow()
  when(boundp('xbWindow) && xbWindow && member(xbWindow hiGetWindowList())
    hiCloseWindow(xbWindow))
  xbWindow = nil
  hiRegTimer("xbCloseSource()" 10)
)

; Layout XL can also open a read-only schematic for this exact design.
; Never close an unrelated editor, a writable view or a pre-existing window.
procedure(xbCloseSource()
  let((cv count)
    count = 0
    when(boundp('xbPriorWindows)
      foreach(win setof(w hiGetWindowList() !member(w xbPriorWindows))
        when(member(win hiGetWindowList())
          cv = geGetWindowCellView(win)
          when(cv && cv~>libName == xbLib && cv~>cellName == xbCell &&
              cv~>viewName == "schematic" && cv~>mode == "r"
            hiCloseWindow(win)
            count = count + 1))))
    fprintf(xbEvents "SOURCE_CLOSED %d\n" count)
    hiRegTimer("xbEndEditors()" 10)
  )
)

; Isolated comparison only. Keep the same UI entry point and exit timing.
; Check the exact set of extra editors before delegating their close to CIW.
procedure(xbOpenEditors()
  let((others cv)
    xbValid()
    unless(member(xbWindow hiGetWindowList()) && !member(xbWindow xbPriorWindows)
      error("Missing disposable layout\n"))
    others = setof(w hiGetWindowList() w != xbWindow && !member(w xbPriorWindows))
    foreach(win others
      cv = geGetWindowCellView(win)
      unless(cv && cv~>libName == xbLib && cv~>cellName == xbCell &&
             cv~>viewName == "schematic" && cv~>mode == "r"
        error("Unexpected editor\n")))
    fprintf(xbEvents "EDITORS_OPEN %d\n" 1 + length(others))
  )
)

; A second marker separates SKILL exit bookkeeping from the final process
; status. Neither marker can substitute for waiting for the process.
procedure(xbExitObserved()
  let((out)
    out = outfile(getShellEnvVar("XB_EVENTS") "a")
    when(out
      fprintf(out "EXIT_AFTER\n")
      close(out)))
)

procedure(xbEndEditors()
  if(equal(getShellEnvVar("XB_CIW_EDITORS") "yes") && boundp('xbWindow) && xbWindow then
    xbOpenEditors()
  else
    when(hiSync('deferredDelete) && boundp('xbPriorWindows) &&
         !setof(w hiGetWindowList() !member(w xbPriorWindows))
      fprintf(xbEvents "EDITORS_CLOSED\n")))
  ; Only close the idle manager explicitly opened by this isolated test.
  ; No copy, rename or library editing job is ever submitted.
  when(equal(getShellEnvVar("XB_MANAGER") "yes")
    fprintf(xbEvents "MANAGER_%s\n" if(ddsCloseLibManager() then "CLOSED" else "OPEN")))
  fprintf(xbEvents "STOP\n")
  close(xbEvents)
  ; Use the application's own File -> Exit path in this disposable GUI.
  ; The confirmation preference lives only in this process.
  envSetVal("ddserv.ciw" "promptOnExit" 'boolean nil)
  regExitAfter('xbExitObserved)
  hiRegTimer("hiEnqueueCmd(\"ciwHiExit()\")" 15)
)

procedure(xbWatch()
  if(isFile(getShellEnvVar("XB_STOP")) then
    foreach(binding xbSavedKeys
      hiSetBindKey("Layout" car(binding) or(cadr(binding) "")))
    xbSavedKeys = nil
    ; Measurements and command acknowledgements have ended. Return the
    ; disposable editor to the edit level before releasing the hierarchy.
    when(boundp('xbWindow) && xbWindow && member(xbWindow hiGetWindowList())
      leSetStopLevelToEditLevel(xbWindow))
    if(equal(getShellEnvVar("XB_CIW_EDITORS") "yes") then
      hiRegTimer("xbEndEditors()" 35)
    else
      hiRegTimer("xbCloseTestWindow()" 15))
  else
    hiRegTimer("xbWatch()" 5)
  )
)

procedure(xbStart()
  unless(hiGraphicMode() && equal(getShellEnvVar("XB_DISPOSABLE") "layout-test")
    error("Requires isolated runner\n"))
  xbSavedKeys = nil
  xbEvents = outfile(getShellEnvVar("XB_EVENTS") "w")
  xbLib = getShellEnvVar("XB_LIB")
  xbCell = getShellEnvVar("XB_CELL")
  xbSelection = equal(getShellEnvVar("XB_SELECTION") "yes")
  when(xbSelection && xbCell != "XBridgeStress" error("Wrong selection fixture\n"))
  xbLayer = list(getShellEnvVar("XB_LAYER") "drawing")
  unless(ddGetObj(xbLib xbCell "layout") error("Unknown cellview\n"))
  fprintf(xbEvents "START\n")
  drain(xbEvents)
  hiRegTimer("xbWatch()" 5)
  xbLCV = list(xbLib xbCell "layout")
  if(equal(getShellEnvVar("XB_MANAGER") "yes") then
    hiRegTimer("xbStartManager()" 10)
  else
    hiRegTimer("xbOpen()" 25))
)
