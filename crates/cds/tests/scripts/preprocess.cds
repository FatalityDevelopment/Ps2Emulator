const HEALTH_ADDR = $00123456
const MAX_HP 9999
const DEBUG 1
alias hp_reg = $v0
alias dmg_reg $a0

macro set_reg(reg, val)
  addiu reg, $zero, val
endmacro

macro add3 dest, s1, s2, s3
  add dest, s1, s2
  add dest, dest, s3
endmacro

address $00100000
lib_strcpy:
  jr $ra
  nop
main:
  set_reg(hp_reg, MAX_HP)
  add3 $v0, $a0, $a1, $a2
  setreg dmg_reg, HEALTH_ADDR
if DEBUG
  log "debug build"
else
  log "release build"
endif
if $t0 == 0x05
  nop
endif
repeat 4
  nop
endrepeat
while $t0 != 0
  addiu $t0, $t0, -1
endwhile
extern function str_copy(dst, src) at :lib_strcpy
str_copy($t0, $t1)
function double_it(n) {
  addu $v0, n, n
}
double_it($t0)
