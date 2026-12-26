#include <stdint.h>
#include <stdio.h>
#include <sqlcli.h>
_Static_assert(sizeof(SQLINTEGER)==8,"SQLINTEGER ABI");
_Static_assert(sizeof(SQLUINTEGER)==8,"SQLUINTEGER ABI");
_Static_assert(sizeof(SQLHANDLE)==8,"SQLHANDLE ABI");
_Static_assert(sizeof(SQLRETURN)==2,"SQLRETURN ABI");
_Static_assert(sizeof(SQLBIGINT)==8,"SQL_C_SBIGINT ABI");
_Static_assert(SQL_C_DOUBLE==SQL_DOUBLE,"SQL_C_DOUBLE alias");
_Static_assert(SQL_C_CHAR==SQL_CHAR,"SQL_C_CHAR alias");
int main(void) {
 SQLHENV environment=SQL_NULL_HANDLE;
 if(SQLAllocHandle2(SQL_HANDLE_ENV,SQL_NULL_HANDLE,&environment,1)!=SQL_SUCCESS) return 1;
 if(SQLSetEnvAttr(environment,SQL_ATTR_ODBC_VERSION,(SQLPOINTER)(uintptr_t)SQL_OV_ODBC3,0)!=SQL_SUCCESS) return 2;
 if(SQLFreeHandle(SQL_HANDLE_ENV,environment)!=SQL_SUCCESS) return 3;
 puts("C ABI and explicit multithread environment initialization passed");
 return 0;
}
