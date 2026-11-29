implicit none
double precision :: x,y
integer :: n
integer, allocatable :: seed(:)
call random_seed(size=n)
allocate (seed(n))
call random_seed(get=seed)
call random_number(x)
call random_seed(put=seed)
call random_number(y)
print *, x == y
call random_number(y)
print *, x /= y
end
