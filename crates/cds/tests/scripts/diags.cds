address $00100001
address $00100000
address $123456789
hexcode zz
setreg q9, 1
li t0, x
la t0, :missing
beq t0, t1, :missing
mem[$999999] a0 = 1
pointer $1 = 2
log oops
freeze byte $00200000 = $1FF
cond mem[$1] != 1
timer 0
endtimer
endcond
}
dup:
nop
dup:
j :far
lw t0, lo(:hiaddr)
blt t0, t1
jr ra
address $00100800
beq t0, t0, :x
j :x
lui t0, hi(:nowhere)
address $20000000
far:
address $00108000
hiaddr:
x:
watchpoint $1 0
scope open {
