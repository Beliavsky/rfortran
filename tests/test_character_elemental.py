"""General elemental scalar results, including caller-sized CHARACTER buffers."""
import unittest
import test_deallocate
from test_record_read import ROOT

class CharacterElemental(unittest.TestCase):
    check=test_deallocate.Deallocate.check
    reject=test_deallocate.Deallocate.reject

    def test_original_example(self):
        self.check((ROOT/'tests/143_character_elemental.f90').read_text(),
                   "        ab@        cd@        ef@\n")

    def test_scalar_arrays_aliases_and_early_return(self):
        self.check("""module strings
contains
elemental function join(a,b) result(c)
character(len=*),intent(in)::a,b
character(len=len(a)+len(b))::c
if (len_trim(a)==0) then
c=b
return
end if
c=trim(a)//trim(b)
end function join
end module strings
program main
use strings
character(len=2)::a(3)
character(len=4)::b(3)
a=['a ','  ','c ']
b=join(a,'!')
print '(3(a,1x))',b
print '(a)',join('  ','ok')
a=join(a,'?')
print '(3(a,1x))',a
b=join(join(a,'@'),'#')
print '(3(a,1x))',b
end program main
""", "a!   !    c!   \nok  \na? ?  c? \na?@# ?@#  c?@# \n")

    def test_logical_and_numeric_results_with_character_inputs(self):
        self.check("""program main
logical::mask(3)
integer::n(3)
mask=same_text(['ab','cd','ab'],'ab')
n=length_text(['ab','cd','ef'])
print *,mask,n
print *,positive([-1,0,2])
contains
elemental logical function same_text(a,b)
character(len=*),intent(in)::a,b
same_text=a==b
end function same_text
elemental integer function length_text(a)
character(len=*),intent(in)::a
length_text=len_trim(a)
end function length_text
elemental logical function positive(n)
integer,intent(in)::n
positive=n>0
end function positive
end program main
""", "T F T 2 2 2\nF F T\n")

    def test_different_argument_lengths_and_empty_array(self):
        self.check("""program main
character(len=5)::out(2)
character(len=3)::empty(0)
out=join(['a','b'],['xx','yy'])
print '(2(a,1x))',out
print *,len(join('a','xyz'))
print *,size(join([character(len=2)::], '!'))
empty=join([character(len=2)::],'!')
print *,size(empty),len(empty)
contains
elemental function join(a,b) result(c)
character(len=*),intent(in)::a,b
character(len=len(a)+len(b))::c
c=a//b
end function join
end program main
""", "axx   byy   \n4\n0\n0 3\n")

    def test_scalar_actual_evaluated_once_and_fixed_dummy(self):
        self.check("""program main
character(len=2)::out(2)
out=choose(['ab','cd'],next())
print '(2(a,1x))',out
contains
impure integer function next()
print *,'called'
next=1
end function next
elemental character(len=2) function choose(a,n)
character(len=2),intent(in)::a
integer,intent(in)::n
if (n>0) then
choose=a
else
choose='??'
end if
end function choose
end program main
""", "called\nab cd \n")

    def test_sections_substrings_and_fixed_dummy_length(self):
        self.check("""program main
character(len=3)::a(3)
a=['abc','def','ghi']
print '(2(a,1x))',first_two(a(3:1:-2))
print '(a)',first_two(a(1)(2:3))
contains
elemental function first_two(a) result(b)
character(len=2),intent(in)::a
character(len=len(a))::b
b=a
end function first_two
end program main
""", "gh ab \nbc\n")

    def test_condition_recomputed_and_impure_elemental(self):
        self.check("""program main
integer::i
character(len=1)::a(3),b(2)
a=['a','b',' ']
i=1
do while(nonblank(a(i)))
i=i+1
end do
print *,i
b=traced(a(:2))
print '(2a)',b
contains
elemental logical function nonblank(a)
character(len=*),intent(in)::a
nonblank=len_trim(a)>0
end function nonblank
impure elemental function traced(a) result(b)
character(len=*),intent(in)::a
character(len=len(a))::b
print '(a)',a
b=a
end function traced
end program main
""", "3\na\nb\nab\n")

    def test_mismatched_shapes_and_types(self):
        routine="""contains
elemental function join(a,b) result(c)
character(len=*),intent(in)::a,b
character(len=len(a)+len(b))::c
c=a//b
end function join
end program main"""
        self.reject("program main\nprint *,join(['a','b'],['x','y','z'])\n"+routine,"nonconforming")
        self.reject("program main\nprint *,join(1,'a')\n"+routine,"CHARACTER actual")

    def test_runtime_sized_character_actuals(self):
        # Array calls whose CHARACTER actuals have run-time extents loop over
        # the elements: ALLOCATABLE arrays and their sections, assumed-length
        # dummies, and records with CHARACTER components compared by a
        # defined operator.
        self.check("""module m
implicit none
type :: contract
character(len=4) :: stock
real :: strike
end type
interface operator (==)
module procedure eq
end interface
contains
elemental logical function same(a, b)
character(len=*), intent(in) :: a, b
same = a == b
end function
elemental integer function width(a)
character(len=*), intent(in) :: a
width = len_trim(a)
end function
elemental logical function eq(x, y)
type(contract), intent(in) :: x, y
eq = x%stock == y%stock .and. x%strike == y%strike
end function
end module
use m
character(len=4), allocatable :: w(:)
type(contract), allocatable :: c(:)
integer :: n
n = 3
allocate (w(n), c(n))
w = ["ab  ", "ab  ", "cde "]
print *, same(w(2:), w(:n-1)), same(w, w)
print *, width(w), sum(width(w(2:n)))
c%stock = w
c%strike = [1.0, 1.0, 2.0]
print *, c(2:) == c(:n-1)
print *, count(c == c(1))
end
""", " T F T T T\n 2 2 3 5\n T F\n 2\n")

    def test_result_length_from_dummies_on_runtime_arrays(self):
        # character(len=len(text)) takes the length of the actual's elements
        # when the function is applied to an ALLOCATABLE array.
        self.check("""module m
implicit none
contains
elemental function replace_char(text,old_char,new_char) result(new_text)
character (len=*), intent(in) :: text,old_char,new_char
character (len=len(text))     :: new_text
integer                       :: i
new_text = text
do i=1,len(text)
   if (index(old_char,new_text(i:i)) /= 0) new_text(i:i) = new_char
end do
end function replace_char
elemental function join(a,b) result(c)
character(len=*),intent(in)::a,b
character(len=len(a)+len(b))::c
c=a//b
end function join
end module m
program p
use m
implicit none
character (len=100), allocatable :: s(:)
character (len=4), allocatable :: t(:)
integer :: n
read (*,*) n
allocate (s(n), t(n))
s = ["a_b  ","c_d_e","f    "]
s = replace_char(s,"_",",")
print "(a)", (trim(s(n)), n=1,size(s))
t = ["ab","cd","ef"]
print "(3('[',a,']'))", join(t,"xy")
print *, len(join(t,"xy")), size(join(t,"xy"))
end program p
""", "a,b\nc,d,e\nf\n[ab  xy][cd  xy][ef  xy]\n 6 3\n", data="3\n")

    def test_named_arguments_and_formatted_write(self):
        self.check("""program main
write(*,'(a)',advance='no')copy(a='ab')
write(*,'(a)')copy(a='cd')
write(*,'(2a)')copy(['x','y'])
contains
elemental function copy(a) result(b)
character(len=*),intent(in)::a
character(len=len(a))::b
b=a
end function copy
end program main
""", "abcd\nxy\n")

    def test_unsupported_contexts_are_diagnosed(self):
        routine="""contains
elemental integer function width(a)
character(len=*),intent(in)::a
width=len_trim(a)
end function width
end program main"""
        self.reject("program main\ninteger::x(2)\ncharacter(len=1)::text(2)\nx=1\ntext=['a','b']\nwhere(x>0)x=width(text)\n"+routine,
                    "inside WHERE")
        # A scalar call with a runtime TRIM actual is an ordinary call.
        self.check("program main\ncharacter(len=2)::text\ntext='a'\nprint *,width(trim(text))\n"+routine, "1\n")
        self.reject("""module data
integer::host(1)
contains
impure elemental function copy(a) result(b)
character(len=*),intent(in)::a
character(len=len(a))::b
if(host(1)>0)then
b=a
else
b='?'
end if
end function copy
end module data
program main
use data
print *,copy('a')
end program main
""", "uninitialized")
        # Module host association is supported; initialized host storage must
        # also be visible to the expanded CHARACTER procedure.
        self.check("""module data
integer::host(1)=1
contains
impure elemental function copy(a) result(b)
character(len=*),intent(in)::a
character(len=len(a))::b
if(host(1)>0)then
b=a
else
b='?'
end if
end function copy
end module data
program main
use data
print *,copy('a')
end program main
""", "a\n")

    def test_uninitialized_input_and_purity(self):
        self.reject("""program main
character(len=2)::text
print *,copy(text)
contains
elemental function copy(a) result(b)
character(len=*),intent(in)::a
character(len=len(a))::b
b=a
end function copy
end program main
""", "uninitialized variable")
        self.reject("""program main
print *,copy('ab')
contains
elemental function copy(a) result(b)
character(len=*),intent(in)::a
character(len=len(a))::b
print *,a
b=a
end function copy
end program main
""", "external I/O")

if __name__=='__main__':
    unittest.main()
