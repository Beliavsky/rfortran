"""Variables reached by USE from another module behave as local variables:
a component of an array of a derived type the variable's module itself got
by USE has the type of the component when it is an actual argument of a
generic procedure, and a timing intrinsic such as SYSTEM_CLOCK can set one.

Run after cargo build --release: python tests/test_use_associated_components.py
Set RFORT_TEST_COMPILER to check another compiler build.
"""
import unittest

import test_deallocate

TYPES = '''module types_mod
implicit none
private
public :: quote, set_alloc
type contract
   character (len=4) :: option_type = "call"
   real :: strike = 0
end type contract
type quote
   type(contract) :: option
end type quote
interface set_alloc
   module procedure set_alloc_character_vec, set_alloc_real_vec
end interface set_alloc
contains
subroutine set_alloc_character_vec(xx, yy)
character (len=*), intent(in) :: xx(:)
character (len=*), intent(out), allocatable :: yy(:)
allocate (yy(size(xx)))
yy = xx
end subroutine set_alloc_character_vec
subroutine set_alloc_real_vec(xx, yy)
real, intent(in) :: xx(:)
real, intent(out), allocatable :: yy(:)
allocate (yy(size(xx)))
yy = xx
end subroutine set_alloc_real_vec
end module types_mod

module vars_mod
use types_mod, only: quote, set_alloc
implicit none
type(quote), allocatable :: q(:)
type(quote) :: one
character (len=10), allocatable :: flag(:)
real, allocatable :: strikes(:)
end module vars_mod
'''

IN_MODULE_PROCEDURE = TYPES + '''
module parts_mod
use vars_mod
implicit none
contains
subroutine part_1()
allocate (q(2))
q(2)%option%option_type = "put"
q%option%strike = [10.0, 20.0]
one%option%strike = 5
call set_alloc(q%option%option_type, flag)
call set_alloc(q%option%strike, strikes)
print "(2(1x,a),2f6.1)", flag, strikes
call set_alloc([one%option%strike], strikes)
print "(f6.1)", strikes
end subroutine part_1
end module parts_mod

program main
use parts_mod
implicit none
call part_1()
end program main
'''

IN_MAIN_PROGRAM = TYPES + '''
program main
use vars_mod
implicit none
allocate (q(2))
q(2)%option%option_type = "put"
q%option%strike = [10.0, 20.0]
call set_alloc(q%option%option_type, flag)
call set_alloc(q%option%strike, strikes)
print "(2(1x,a),2f6.1)", flag, strikes
end program main
'''


TIMING_OUTPUTS = '''module vars_mod
implicit none
integer :: t1, rate
real :: cpu
character (len=8) :: day
end module vars_mod

module parts_mod
use vars_mod
implicit none
contains
subroutine part_1()
call system_clock(t1, rate)
call cpu_time(cpu)
call date_and_time(date=day)
print "(2l2,i2)", rate > 0, cpu >= 0, len_trim(day)
end subroutine part_1
end module parts_mod

program main
use vars_mod
use parts_mod
implicit none
call part_1()
call system_clock(t1)
print "(l2)", t1 >= 0
end program main
'''


class UseAssociatedComponents(unittest.TestCase):
    check = test_deallocate.Deallocate.check
    # gfortran warns of array temporaries for the component actuals, so the
    # output is compared with the expected text only.

    def test_components_in_a_module_procedure(self):
        self.check(IN_MODULE_PROCEDURE, ' call       put         10.0  20.0\n   5.0\n', reference=False)

    def test_components_in_the_main_program(self):
        self.check(IN_MAIN_PROGRAM, ' call       put         10.0  20.0\n', reference=False)

    def test_use_associated_timing_intrinsic_outputs(self):
        self.check(TIMING_OUTPUTS, ' T T 8\n T\n')


if __name__ == '__main__':
    unittest.main()
