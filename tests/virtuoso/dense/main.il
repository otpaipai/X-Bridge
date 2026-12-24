; A display workload, not a functional circuit. All PDK instances use the
; technology's default parameters. No PDK definitions or CDF are changed.
procedure(xbStressDevice(cv master name point)
  let((inst)
    unless(cv~>libName == vsdLib error("Wrong target\n"))
    inst = dbCreateParamInstByMasterName(cv "gpdk045" master "layout" name point "R0" 1 nil)
    unless(inst && inst~>master && inst~>master~>bBox
      error("Device unavailable %s\n" master))
    inst
  )
)

procedure(xbPopulate(cv original)
  let((types point x y kind m1 m2 m3 m4)
    unless(cv~>libName == vsdLib && original~>mode == "r"
      error("Unexpected database mode\n"))
    types = list("nmos1v" "pmos1v" "nmos2v" "pmos2v" "nmos1v_lvt" "pmos1v_hvt")
    m1 = list("Metal1" "drawing")
    m2 = list("Metal2" "drawing")
    m3 = list("Metal3" "drawing")
    m4 = list("Metal4" "drawing")
    unless(dbCreateInst(cv original "AMP" 57:12 "R0")
      error("Cannot reference the original\n"))
    for(row 0 7
      y = 4.0 + row * 6
      for(col 0 11
        x = 3.0 + col * 4
        point = list(x y)
        kind = nth(mod(row+col 6) types)
        xbStressDevice(cv kind sprintf(nil "M%d_%d" row col) point)
        foreach(path list(
          list(m1 list(list(x-0.45 y-0.5) list(x-0.45 y+1.5) list(x+1.5 y+1.5)))
          list(m2 list(list(x+0.5 y-1.0) list(x+1.75 y-1.0) list(x+1.75 y+2.0))))
          unless(dbCreatePath(cv car(path) cadr(path) 0.12)
            error("Route creation failed\n")))
        foreach(dx list(-0.45 1.5)
          unless(dbCreateRect(cv m1 list(list(x+dx-0.14 y+1.36) list(x+dx+0.14 y+1.64)))
            error("Pad creation failed\n")))
      )
      for(lane 0 3
        unless(dbCreatePath(cv m3 list(list(1.0 y+2.0+lane*0.35)
                                        list(75.0 y+2.0+lane*0.35)) 0.16)
          error("Horizontal bus failed\n")))
      unless(dbCreateLabel(cv m2 list(51.0 y+1.0) sprintf(nil "R%02d" row)
        "centerLeft" "R0" "roman" 0.8) error("Label creation failed\n"))
    )
    for(col 0 11
      x = 1.0 + col * 4
      for(lane 0 3
        unless(dbCreatePath(cv m4 list(list(x+lane*0.32 1.0)
                                        list(x+lane*0.32 53.0)) 0.12)
          error("Vertical bus failed\n"))))
    for(i 0 3
      xbStressDevice(cv if(mod(i 2)==0 then "nmoscap1v" else "nmoscap2v")
        sprintf(nil "C%d" i) list(56+i*6 43))
    )
    t
  )
)

procedure(xbArray(cv tile)
  let((x y)
    unless(cv~>libName == vsdLib && tile~>libName == vsdLib error("Wrong array target\n"))
    for(row 0 5
      for(col 0 7
        x = col * 80
        y = row * 60
        unless(dbCreateInst(cv tile sprintf(nil "B%d_%d" row col) list(x y) "R0")
          error("Array placement failed\n"))
        unless(dbCreateLabel(cv list("Metal3" "drawing") list(x+54 y+54)
          sprintf(nil "XB %02d" row*8+col) "centerLeft" "R0" "roman" 1.8)
          error("Block label failed\n"))
      )
    )
    t
  )
)
