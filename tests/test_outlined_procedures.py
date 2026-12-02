"""Module subroutines with assumed-shape array or CHARACTER dummies are
compiled once, out of line: the subroutine copied into each call site only
copies those dummies into module storage, calls the out-of-line body and
copies back what the body may define. OPTIONAL, ALLOCATABLE, TARGET and
INTENT(OUT) dummies, OPTIONAL dummies passed on, and recursion through a
generic name, which is not outlined, must behave as before. Small
subroutines are outlined here only because RFORT_OUTLINE_ALL is set.

Run after cargo build --release: python tests/test_outlined_procedures.py
Set RFORT_TEST_COMPILER to check another compiler build.
"""
import os
import subprocess
import tempfile
import unittest
from pathlib import Path

import test_deallocate
from test_record_read import COMPILER

OPTIONAL_ARGUMENTS = '''module m
implicit none
type :: q
  character(len=4) :: sym
  real :: strike
end type
contains
subroutine write_format(fmt, outu)
character(len=*), intent(in), optional :: fmt
integer, intent(in) :: outu
if (present(fmt)) then
  write (outu, "(a)") "fmt=" // fmt
else
  write (outu, "(a)") "no fmt"
end if
end subroutine
logical function default(x, opt)
logical, intent(in) :: x
logical, intent(in), optional :: opt
default = x
if (present(opt)) default = opt
end function
subroutine summary(xx, title, flags, out, grown, label, verbose)
type(q), intent(in) :: xx(:)
character(len=*), intent(in), optional :: title
integer, intent(in), optional :: flags(:)
real, intent(out), allocatable, optional :: out(:)
integer, intent(in out), allocatable :: grown(:)
character(len=*), intent(in), optional :: label
logical, intent(in), optional :: verbose
integer :: i
call write_format(title, 6)
call write_format(outu=6, fmt=label)
if (present(flags)) print *, "flags", sum(flags), size(flags)
if (default(.false., verbose)) print *, "verbose"
do i = 1, size(xx)
  print *, xx(i)%sym, xx(i)%strike
end do
if (present(out)) out = xx%strike * 2
if (allocated(grown)) then
  grown = [grown, size(grown) + 1]
else
  grown = [1]
end if
end subroutine
subroutine sort_by_strike(xx)
type(q), intent(in out), target :: xx(:)
type(q), pointer :: yy(:)
type(q) :: t
yy => xx
if (yy(1)%strike > yy(2)%strike) then
  t = yy(1); yy(1) = yy(2); yy(2) = t
end if
end subroutine
subroutine fill(v, s)
real, intent(out) :: v(:,:)
character(len=*), intent(out) :: s
v = 7
s = "filled"
end subroutine
end module
program p
use m
implicit none
type(q) :: a(3)
real, allocatable :: r(:)
integer, allocatable :: g(:)
real :: w(2,3)
character(len=8) :: s
a%sym = ["ab  ","cd  ","ef  "]
a%strike = [3.0, 1.0, 2.0]
call summary(a, "T1", grown=g)
call summary(a(2:), flags=[1,2,3], out=r, grown=g, label="L", verbose=.true.)
print *, r, g
call sort_by_strike(a(1:2))
print *, a%strike
w = 0
call fill(w(:,2:), s)
print *, w, "[", s, "]"
end program
'''

OPTIONAL_ARGUMENTS_OUTPUT = '''fmt=T1
no fmt
 ab   3.0
 cd   1.0
 ef   2.0
no fmt
fmt=L
 flags 6 3
 verbose
 cd   1.0
 ef   2.0
 2.0 4.0 1 2
 1.0 3.0 2.0
 0.0 0.0 7.0 7.0 7.0 7.0 [filled  ]
'''

PASSED_ON = '''module m2
implicit none
type :: rec
  integer :: n = 5
  real :: v
end type
contains
subroutine inner(x, w)
real, intent(in) :: x(:)
real, intent(in), optional :: w(:)
if (present(w)) then
  print *, "weighted", sum(x*w)
else
  print *, "plain", sum(x)
end if
end subroutine
subroutine outer(x, w)
real, intent(in) :: x(:)
real, intent(in), optional :: w(:)
call inner(x, w)
call inner(w=w, x=x)
end subroutine
subroutine reset(r)
type(rec), intent(out) :: r(:)
r%v = 1.5
end subroutine
subroutine pad(s, t)
character(len=6), intent(in out) :: s
character(len=*), intent(in) :: t
s = trim(s) // t
end subroutine
real function total(x)
real, intent(in) :: x(:)
call outer(x)
total = sum(x)
end function
end module
program p2
use m2
implicit none
real :: a(3) = [1.0, 2.0, 3.0]
real :: t
type(rec) :: r(2)
character(len=6) :: s = "ab"
call outer(a, [1.0, 0.0, 1.0])
call outer(a(2:))
r%n = 0
call reset(r)
print *, r%n, r%v
call pad(s, "cd")
print *, "[", s, "]"
t = total(a)
print *, t
end program
'''

PASSED_ON_OUTPUT = ''' weighted 4.0
 weighted 4.0
 plain 5.0
 plain 5.0
 5 5 1.5 1.5
 [abcd  ]
 plain 6.0
 plain 6.0
 6.0
'''

RECURSIVE_GENERIC = '''module m3
implicit none
interface show
  module procedure show_vec, show_int
end interface
contains
recursive subroutine show_vec(x)
real, intent(in) :: x(:)
print *, "vec", size(x)
if (size(x) > 1) call show(x(2:))
end subroutine
subroutine show_int(n)
integer, intent(in) :: n
print *, n
end subroutine
end module
program p3
use m3
call show([1.0, 2.0, 3.0])
end program
'''

RECURSIVE_GENERIC_OUTPUT = """ vec 3
 vec 2
 vec 1
"""


ELEMENTAL_CHARACTER = '''module m4
implicit none
type :: d
   integer :: year, month
end type d
contains
elemental function date_number(date,period) result(ii)
type(d), intent(in) :: date
character (len=*), intent(in) :: period
integer :: ii
select case (period)
   case ("year")
      ii = date%year
   case default
      ii = date%month
end select
end function date_number
subroutine show(ivec, n)
integer, intent(in) :: ivec(:)
integer, intent(out) :: n
n = sum(ivec)
end subroutine show
subroutine pos(dates,period,n)
type(d), intent(in) :: dates(:)
character (len=*), intent(in) :: period
integer, intent(out) :: n
call show(date_number(dates,period),n)
end subroutine pos
end module m4
program main
use m4
implicit none
type(d) :: x(3)
integer :: n
x = [d(2001,1), d(2002,2), d(2003,3)]
call pos(x, "year", n)
print *, n
call pos(x, "month", n)
print *, n
end program main
'''

ELEMENTAL_CHARACTER_OUTPUT = ' 6006\n 6\n'


MODULE_EXTENT = '''module m5
implicit none
type mdy
  integer :: month, day, year
end type
type my
  integer :: month, year
end type
type(mdy), allocatable :: g(:)
contains
elemental function to_my(x) result(y)
type(mdy), intent(in) :: x
type(my) :: y
y%month = x%month
y%year = x%year
end function
subroutine show()
type(my) :: r(size(g))
r = to_my(g)
print *, r%month, r%year
end subroutine
end module m5
program p
use m5
implicit none
g = [mdy(1, 5, 2012), mdy(3, 6, 2013), mdy(7, 1, 2014)]
call show()
end program
'''

MODULE_EXTENT_OUTPUT = ' 1 3 7 2012 2013 2014\n'


RUNTIME_DIM = '''module m6
implicit none
contains
subroutine combine(xx,yy,idim,combined)
real, intent(in)  :: xx(:,:),yy(:,:)
integer, intent(in)  :: idim
real, allocatable, intent(out) :: combined(:,:)
integer :: jdim,nx,ny,ncommon
nx = size(xx,idim)
ny = size(yy,idim)
jdim = 3 - idim
ncommon = size(xx,jdim)
print *, "nx ny ncommon", nx, ny, ncommon, lbound(xx,idim), ubound(yy,jdim)
if (idim == 1) then
   allocate (combined(nx+ny,ncommon))
   combined(:nx,:) = xx
   combined(nx+1:,:) = yy
else
   allocate (combined(ncommon,nx+ny))
   combined(:,:nx) = xx
   combined(:,nx+1:) = yy
end if
end subroutine combine
end module m6
program main
use m6
implicit none
real :: a(2,3), b(1,3), c(2,1)
real, allocatable :: z(:,:)
integer :: d
a = reshape([1,2,3,4,5,6],[2,3]); b = 7; c = 8
call combine(a,b,1,z)
print *, shape(z), z
d = 2
call combine(a,c,d,z)
print *, shape(z), z
end program main
'''

RUNTIME_DIM_OUTPUT = ' nx ny ncommon 2 1 3 1 3\n 3 3 1.0 2.0 7.0 3.0 4.0 7.0 5.0 6.0 7.0\n nx ny ncommon 3 1 2 1 2\n 2 4 1.0 2.0 3.0 4.0 5.0 6.0 8.0 8.0\n'


PARTLY_DEFINED = '''module m7
implicit none
contains
subroutine fill(x, n)
real, intent(inout) :: x(:)
integer, intent(in) :: n
x(n) = 2.0
end subroutine
end module m7
use m7
implicit none
real :: a(3)
a(1) = 1.0
call fill(a, 3)
print *, a(1), a(3)
end
'''

PARTLY_DEFINED_OUTPUT = ' 1.0 2.0\n'


ADVANCE_FUNCTION = '''module m8
implicit none
contains
elemental function default_character(def,opt) result(yy)
character (len=*), intent(in)           :: def
character (len=*), intent(in), optional :: opt
character (len=len(def))                :: yy
if (present(opt)) then
   yy = opt
else
   yy = def
end if
end function default_character
subroutine write_format(format_str,iunit,advance)
character (len=*), intent(in), optional :: format_str
integer          , intent(in), optional :: iunit
character (len=*), intent(in), optional :: advance
integer                                 :: iu
if (.not. present(format_str)) return
if (present(iunit)) then
   iu = iunit
else
   iu = 6
end if
if (format_str /= "") write (iu,format_str,advance=default_character("yes",advance))
end subroutine write_format
end module m8
use m8
call write_format("('a')", advance="no")
call write_format("('b')")
call write_format("('c')", 6, "yes")
end
'''

ADVANCE_FUNCTION_OUTPUT = 'ab\nc\n'


AUTOMATIC_ARRAYS = '''module m9
implicit none
contains
subroutine change_pos(ivec,ipos)
integer, intent(in)               :: ivec(:)
integer, intent(out), allocatable :: ipos(:)
integer                           :: i,jpos(size(ivec)),n,m
real :: e(1-size(ivec):2)
n = size(ivec)
if (n < 1) then
   allocate (ipos(0))
   return
end if
e = 1.5
jpos(1) = 1
m = 1
do i=2,n
   if (ivec(i) /= ivec(i-1)) then
       m = m + 1
       jpos(m) = i
   end if
end do
ipos = jpos(:m)
print *, lbound(e), ubound(e), sum(e)
end subroutine change_pos
end module m9
use m9
integer, allocatable :: p(:)
call change_pos([1,1,2,2,3], p)
print *, p
call change_pos([4,5,5], p)
print *, p
call change_pos([integer::], p)
print *, size(p)
end
'''

AUTOMATIC_ARRAYS_OUTPUT = ' -4 2 10.5\n 1 3 5\n -2 2 7.5\n 1 2\n 0\n'


READ_INTO_DUMMY = '''module m10
contains
subroutine get_text_int(in_unit,text,ii)
integer          , intent(in)  :: in_unit
character (len=*), intent(out) :: text
integer          , intent(out) :: ii
read (in_unit,"(a)") text
read (text,*) ii
end subroutine get_text_int
end module
use m10
character(len=8) :: t
integer :: i
open(10, status='scratch'); write(10,'(a)') '42'; rewind(10)
call get_text_int(10, t, i)
print *, t, i
end
'''

READ_INTO_DUMMY_OUTPUT = ' 42       42\n'


def setUpModule():
    # The programs here are small, which would not be outlined otherwise.
    os.environ['RFORT_OUTLINE_ALL'] = '1'


def tearDownModule():
    os.environ.pop('RFORT_OUTLINE_ALL', None)


def decisions(source):
    with tempfile.TemporaryDirectory(prefix='outlined-') as tmp:
        path = Path(tmp) / 'main.f90'
        path.write_text(source, encoding='utf-8')
        env = dict(os.environ, RFORT_OUTLINE_REPORT='1')
        err = subprocess.run([COMPILER, 'check', path], cwd=tmp, capture_output=True, env=env,
                             text=True, encoding='utf-8', errors='replace', timeout=120).stderr
    found = {}
    for line in err.splitlines():
        if line.startswith('[outline] '):
            name, decision = line[len('[outline] '):].split(': ', 1)
            found[name] = decision
    return found


class OutlinedProcedures(unittest.TestCase):
    check = test_deallocate.Deallocate.check

    def test_optional_allocatable_target_and_intent_out_dummies(self):
        self.check(OPTIONAL_ARGUMENTS, OPTIONAL_ARGUMENTS_OUTPUT)
        found = decisions(OPTIONAL_ARGUMENTS)
        for name in ['summary', 'fill', 'write_format']:
            self.assertEqual(found.get(name), 'outlined', found)
        # Pointers associated with a TARGET array dummy stay associated with
        # the actual, which a copy would break.
        self.assertEqual(found.get('sort_by_strike'), 'dummies not supported', found)

    def test_optional_dummies_passed_on_and_calls_from_functions(self):
        self.check(PASSED_ON, PASSED_ON_OUTPUT)
        found = decisions(PASSED_ON)
        for name in ['inner', 'outer', 'reset', 'pad']:
            self.assertEqual(found.get(name), 'outlined', found)

    def test_recursion_through_a_generic_is_not_outlined(self):
        self.check(RECURSIVE_GENERIC, RECURSIVE_GENERIC_OUTPUT)
        self.assertEqual(decisions(RECURSIVE_GENERIC).get('show_vec'), 'recursive')


    def test_copied_character_dummy_passed_to_an_elemental_function(self):
        self.check(ELEMENTAL_CHARACTER, ELEMENTAL_CHARACTER_OUTPUT)
        self.assertEqual(decisions(ELEMENTAL_CHARACTER).get('pos'), 'outlined')

    def test_automatic_derived_array_sized_by_a_module_allocatable(self):
        # As the copied array dummies of an outlined procedure are.
        self.check(MODULE_EXTENT, MODULE_EXTENT_OUTPUT)

    def test_inquiry_of_a_copied_array_with_a_variable_dim(self):
        self.check(RUNTIME_DIM, RUNTIME_DIM_OUTPUT)
        self.assertEqual(decisions(RUNTIME_DIM).get('combine'), 'outlined')

    def test_actual_with_elements_never_set_is_copied_unchecked(self):
        self.check(PARTLY_DEFINED, PARTLY_DEFINED_OUTPUT)
        self.assertEqual(decisions(PARTLY_DEFINED).get('fill'), 'outlined')

    def test_advance_from_a_function_of_a_copied_dummy(self):
        self.check(ADVANCE_FUNCTION, ADVANCE_FUNCTION_OUTPUT)
        self.assertEqual(decisions(ADVANCE_FUNCTION).get('write_format'), 'outlined')

    def test_automatic_arrays_sized_by_copied_dummies(self):
        self.check(AUTOMATIC_ARRAYS, AUTOMATIC_ARRAYS_OUTPUT)
        self.assertEqual(decisions(AUTOMATIC_ARRAYS).get('change_pos'), 'outlined')

    def test_character_dummy_read_into_is_not_copied(self):
        # Formatted READ needs a CHARACTER variable of fixed length.
        self.check(READ_INTO_DUMMY, READ_INTO_DUMMY_OUTPUT)
        self.assertEqual(decisions(READ_INTO_DUMMY).get('get_text_int'), 'dummies not supported')

if __name__ == '__main__':
    unittest.main()
