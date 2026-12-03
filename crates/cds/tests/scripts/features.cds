address $00100000
start:
  li t0, 5
  li t1, $12345678
  la a0, :data
  setreg v0, $DEADBEEF
  mem.w[$10] a0 += 3
  mem.h[2] a0 = $1234
  load.b t2, mem[4] a0
  store t2, mem[8] a0
  pointer $00400000 + $10 + $20 = $5
  blt t0, t1, :start
  nop
  beq t0, zero, :start
  nop
  jal :start
  nop
  lui t3, hi(:data)
  addiu t3, t3, lo(:data)
  hexcode $01020304
data:
  string "Hi!"
scope inner {
here:
  b :here
  nop
}
freeze half $00200000 = $1234
cond mem[$00300000] == $00000001
  20300004 00000002
endcond
timer 60
  freeze byte $00300008 = $7F
endtimer
assert mem[$00100000] == $00000000
breakpoint
watchpoint rw $00300000 2
log "done"
