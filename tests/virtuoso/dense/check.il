; Fresh-process database readback. No call to the generator.
procedure(vsdCheck()
  let((cv tile amps devs fets caps good kinds names points layers)
    cv = dbOpenCellViewByType(vsdLib "XBridgeStress" "layout" "maskLayout" "r")
    tile = dbOpenCellViewByType(vsdLib "XBridgeTile" "layout" "maskLayout" "r")
    unless(cv && tile error("Cannot reopen generated test design\n"))
    vsdObserve("tech" techGetTechLibName(ddGetObj(vsdLib)))
    vsdObserve("readonly" cv~>mode == "r" && tile~>mode == "r")
    vsdObserve("arrayInstances" length(cv~>instances))
    amps = setof(i tile~>instances i~>libName == getShellEnvVar("XB_LIB") &&
      i~>cellName == getShellEnvVar("XB_CELL") && i~>viewName == "layout" && i~>master~>bBox)
    vsdObserve("originalReferences" length(amps))
    devs = setof(i tile~>instances i~>libName == "gpdk045" && i~>viewName == "layout")
    fets = setof(i devs member(i~>cellName
      list("nmos1v" "pmos1v" "nmos1v_lvt" "pmos1v_hvt" "nmos2v" "pmos2v")))
    caps = setof(i devs member(i~>cellName list("nmoscap1v" "nmoscap2v")))
    good = setof(i devs i~>master~>superMaster && i~>master~>bBox &&
      length(i~>master~>shapes) + length(i~>master~>instances) > 0)
    foreach(d devs
      unless(member(d~>cellName kinds) kinds = cons(d~>cellName kinds)))
    vsdObserve("fets" length(fets))
    vsdObserve("capacitors" length(caps))
    vsdObserve("flavours" length(kinds))
    vsdObserve("nonemptyMasters" length(good))
    vsdObserve("pcellOccurrences" length(good) * length(cv~>instances))
    vsdObserve("tileShapes" length(tile~>shapes))
    vsdObserve("topLabels" length(setof(s cv~>shapes s~>objType == "label")))
    points = cv~>instances~>xy
    names = setof(i cv~>instances i~>libName == vsdLib && i~>cellName == "XBridgeTile" &&
      i~>viewName == "layout" && i~>orient == "R0")
    vsdObserve("allTiles" length(names) == 48)
    vsdObserve("arrayOrigin" length(setof(p points xCoord(p)==0 && yCoord(p)==0)) == 1)
    vsdObserve("arrayFarCorner" length(setof(p points xCoord(p)==560 && yCoord(p)==300)) == 1)
    layers = tile~>shapes~>layerName
    foreach(ly list("Metal1" "Metal2" "Metal3" "Metal4")
      vsdObserve(strcat("has" ly) !null(member(ly layers))))
    dbClose(cv)
    dbClose(tile)
    t
  )
)
