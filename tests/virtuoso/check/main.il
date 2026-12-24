; Existing layout only. Do not create, modify or save a design.
procedure(xbTarget(cv lib cell)
  and(cv equal(cv~>libName lib) equal(cv~>cellName cell)
      equal(cv~>viewName "layout") equal(cv~>mode "r")
      equal(techGetTechLibName(ddGetObj(lib)) getShellEnvVar("XB_TECH")))
)

procedure(xbHasArea(cv)
  let((bb)
    bb = cv~>bBox
    and(bb xCoord(upperRight(bb)) > xCoord(lowerLeft(bb))
        yCoord(upperRight(bb)) > yCoord(lowerLeft(bb))
        (length(cv~>shapes) + length(cv~>instances)) > 0)
  )
)
