procedure(vsdAct()
  let((sourceLib sourceCell original tile top)
    sourceLib = getShellEnvVar("XB_LIB")
    sourceCell = getShellEnvVar("XB_CELL")
    unless(sourceLib && sourceCell && vsdLib != sourceLib &&
      techGetTechLibName(ddGetObj(vsdLib)) == "gpdk045" &&
      techGetTechLibName(ddGetObj(sourceLib)) == "gpdk045"
      error("GPDK045 source and private destination required\n"))
    when(ddGetObj(vsdLib "XBridgeTile") || ddGetObj(vsdLib "XBridgeStress")
      error("Destination exists\n"))
    original = dbOpenCellViewByType(sourceLib sourceCell "layout" "maskLayout" "r")
    unless(original && original~>bBox error("Empty original\n"))
    tile = dbOpenCellViewByType(vsdLib "XBridgeTile" "layout" "maskLayout" "a")
    xbPopulate(tile original)
    vsdObserve("tileInstances" length(tile~>instances))
    unless(dbSave(tile) error("Tile save failed\n"))
    top = dbOpenCellViewByType(vsdLib "XBridgeStress" "layout" "maskLayout" "a")
    xbArray(top tile)
    vsdObserve("arrayInstances" length(top~>instances))
    unless(dbSave(top) && dbClose(top) error("Array save or close failed\n"))
    unless(dbClose(tile) && dbClose(original) error("Cannot close views\n"))
    t
  )
)
