//! Types, constants and functions of tbCLI, the vendor's C interface.
//!
//! The names and signatures are those of the headers shipped with the Tibero 7 client.
//! `SQLINTEGER` is C `long` there, `SQLLEN` is `long` on UNIX and 64-bit on 64-bit Windows.

use std::os::raw::{c_long, c_short, c_uchar, c_ulong, c_ushort, c_void};

pub const SQL_ATTR_ODBC_VERSION: u32 = 200;
pub const SQL_OV_ODBC3: u32 = 3;
pub const SQL_ATTR_AUTOCOMMIT: u32 = 102;
pub const SQL_AUTOCOMMIT_OFF: u32 = 0;
pub const SQL_AUTOCOMMIT_ON: u32 = 1;
pub const SQL_QUERY_TIMEOUT: u32 = 0;
pub const SQL_ATTR_ASYNC_ENABLE: u32 = 4;
pub const SQL_ATTR_ROW_STATUS_PTR: u32 = 25;
pub const SQL_ATTR_ROWS_FETCHED_PTR: u32 = 26;
pub const SQL_ATTR_ROW_ARRAY_SIZE: u32 = 27;
pub const SQL_ASYNC_ENABLE_OFF: u32 = 0;

pub const SQL_CHAR: i32 = 1;
pub const SQL_NUMERIC: i32 = 2;
pub const SQL_DECIMAL: i32 = 3;
pub const SQL_INTEGER: i32 = 4;
pub const SQL_SMALLINT: i32 = 5;
pub const SQL_FLOAT: i32 = 6;
pub const SQL_REAL: i32 = 7;
pub const SQL_DOUBLE: i32 = 8;
pub const SQL_DATETIME: i32 = 9;
pub const SQL_TIME: i32 = 10;
pub const SQL_TIMESTAMP: i32 = 11;
pub const SQL_VARCHAR: i32 = 12;
pub const SQL_BLOB: i32 = 30;
pub const SQL_CLOB: i32 = 40;
pub const SQL_BFLOAT: i32 = 56;
pub const SQL_BDOUBLE: i32 = 57;
pub const SQL_TYPE_DATE: i32 = 91;
pub const SQL_TYPE_TIME: i32 = 92;
pub const SQL_TYPE_TIMESTAMP: i32 = 93;
pub const SQL_LONGVARCHAR: i32 = -1;
pub const SQL_BINARY: i32 = -2;
pub const SQL_VARBINARY: i32 = -3;
pub const SQL_LONGVARBINARY: i32 = -4;
pub const SQL_BIGINT: i32 = -5;
pub const SQL_WCHAR: i32 = -8;
pub const SQL_WVARCHAR: i32 = -9;
pub const SQL_WLONGVARCHAR: i32 = -10;

pub const SQL_C_CHAR: i32 = SQL_CHAR;
pub const SQL_C_DOUBLE: i32 = SQL_DOUBLE;
pub const SQL_C_BINARY: i32 = -2;
pub const SQL_C_SBIGINT: i32 = -25;
pub const SQL_C_TYPE_TIMESTAMP: i32 = SQL_TYPE_TIMESTAMP;

pub const SQL_DESC_TYPE_NAME: u32 = 14;
pub const SQL_NO_NULLS: u32 = 0;
pub const SQL_NULLABLE: u32 = 1;

pub const SQL_ROW_SUCCESS: u32 = 0;
pub const SQL_ROW_NOROW: u32 = 3;
pub const SQL_ROW_SUCCESS_WITH_INFO: u32 = 6;
pub const SQL_PARAM_INPUT: u32 = 1;
pub const SQL_NULL_DATA: i32 = -1;
pub const SQL_SUCCESS: u32 = 0;
pub const SQL_SUCCESS_WITH_INFO: u32 = 1;
pub const SQL_NO_DATA: u32 = 100;
pub const SQL_HANDLE_ENV: u32 = 1;
pub const SQL_HANDLE_DBC: u32 = 2;
pub const SQL_HANDLE_STMT: u32 = 3;
pub const SQL_COMMIT: u32 = 0;
pub const SQL_ROLLBACK: u32 = 1;
pub const SQL_NULL_HANDLE: u32 = 0;

pub type SqlChar = c_uchar;
pub type SqlInteger = c_long;
pub type SqlUInteger = c_ulong;
pub type SqlPointer = *mut c_void;
pub type SqlSmallInt = c_short;
pub type SqlUSmallInt = c_ushort;
pub type SqlReturn = SqlSmallInt;
pub type SqlHandle = SqlInteger;

#[cfg(not(windows))]
pub type SqlLen = c_long;
#[cfg(not(windows))]
pub type SqlULen = c_ulong;
#[cfg(all(windows, target_pointer_width = "64"))]
pub type SqlLen = i64;
#[cfg(all(windows, target_pointer_width = "64"))]
pub type SqlULen = u64;
#[cfg(all(windows, not(target_pointer_width = "64")))]
pub type SqlLen = c_long;
#[cfg(all(windows, not(target_pointer_width = "64")))]
pub type SqlULen = c_ulong;

/// `SQL_TIMESTAMP_STRUCT`. `fraction` counts nanoseconds.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SqlTimestamp {
    pub year: SqlSmallInt,
    pub month: SqlUSmallInt,
    pub day: SqlUSmallInt,
    pub hour: SqlUSmallInt,
    pub minute: SqlUSmallInt,
    pub second: SqlUSmallInt,
    pub fraction: SqlUInteger,
}

macro_rules! api {
    (required { $($name:ident($($arg:ident: $ty:ty),* $(,)?);)* }
     optional { $($opt:ident($($oarg:ident: $oty:ty),* $(,)?);)* }) => {
        /// The functions of a loaded client. The ones that some builds lack are optional.
        #[allow(non_snake_case)]
        pub struct Api {
            $(pub $name: unsafe extern "system" fn($($arg: $ty),*) -> SqlReturn,)*
            $(pub $opt: Option<unsafe extern "system" fn($($oarg: $oty),*) -> SqlReturn>,)*
        }

        impl Api {
            /// # Safety
            /// `library` must be a tbCLI client built from the headers described above, and
            /// must stay loaded for as long as the result is used.
            pub(crate) unsafe fn resolve(library: &libloading::Library) -> Result<Self, &'static str> {
                // The types are those of the vendor's declarations.
                unsafe {
                    Ok(Self {
                        $($name: *library
                            .get(concat!(stringify!($name), "\0").as_bytes())
                            .map_err(|_| stringify!($name))?,)*
                        $($opt: library
                            .get(concat!(stringify!($opt), "\0").as_bytes())
                            .ok()
                            .map(|symbol| *symbol),)*
                    })
                }
            }
        }
    };
}

api! {
    required {
        SQLAllocHandle(kind: SqlSmallInt, input: SqlHandle, output: *mut SqlHandle);
        SQLFreeHandle(kind: SqlSmallInt, handle: SqlHandle);
        SQLSetEnvAttr(environment: SqlHandle, attribute: SqlInteger, value: SqlPointer, length: SqlInteger);
        SQLSetConnectAttr(connection: SqlHandle, attribute: SqlInteger, value: SqlPointer, length: SqlInteger);
        SQLSetStmtAttr(statement: SqlHandle, attribute: SqlInteger, value: SqlPointer, length: SqlInteger);
        SQLConnect(
            connection: SqlHandle,
            server: *mut SqlChar, server_length: SqlSmallInt,
            user: *mut SqlChar, user_length: SqlSmallInt,
            password: *mut SqlChar, password_length: SqlSmallInt,
        );
        SQLDisconnect(connection: SqlHandle);
        SQLEndTran(kind: SqlSmallInt, handle: SqlHandle, completion: SqlSmallInt);
        SQLPrepare(statement: SqlHandle, text: *mut SqlChar, length: SqlInteger);
        SQLNumParams(statement: SqlHandle, count: *mut SqlSmallInt);
        SQLBindParameter(
            statement: SqlHandle,
            number: SqlUSmallInt,
            direction: SqlSmallInt,
            value_type: SqlSmallInt,
            parameter_type: SqlSmallInt,
            size: SqlULen,
            digits: SqlSmallInt,
            value: SqlPointer,
            length: SqlLen,
            indicator: *mut SqlLen,
        );
        SQLExecute(statement: SqlHandle);
        SQLRowCount(statement: SqlHandle, count: *mut SqlInteger);
        SQLNumResultCols(statement: SqlHandle, count: *mut SqlSmallInt);
        SQLDescribeCol(
            statement: SqlHandle,
            number: SqlUSmallInt,
            name: *mut SqlChar, name_capacity: SqlSmallInt, name_length: *mut SqlSmallInt,
            data_type: *mut SqlSmallInt,
            size: *mut SqlULen,
            digits: *mut SqlSmallInt,
            nullable: *mut SqlSmallInt,
        );
        SQLBindCol(
            statement: SqlHandle,
            number: SqlUSmallInt,
            target_type: SqlSmallInt,
            target: SqlPointer,
            length: SqlLen,
            indicator: *mut SqlLen,
        );
        SQLFetch(statement: SqlHandle);
        SQLGetData(
            statement: SqlHandle,
            number: SqlUSmallInt,
            target_type: SqlSmallInt,
            target: SqlPointer,
            length: SqlLen,
            indicator: *mut SqlLen,
        );
        SQLGetDiagRec(
            kind: SqlSmallInt,
            handle: SqlHandle,
            record: SqlSmallInt,
            state: *mut SqlChar,
            native: *mut SqlInteger,
            message: *mut SqlChar,
            capacity: SqlSmallInt,
            length: *mut SqlSmallInt,
        );
    }
    optional {
        SQLAllocHandle2(kind: SqlSmallInt, input: SqlHandle, output: *mut SqlHandle, multithread: SqlSmallInt);
        SQLCancel(statement: SqlHandle);
        SQLColAttribute(
            statement: SqlHandle,
            number: SqlUSmallInt,
            field: SqlUSmallInt,
            text: SqlPointer, capacity: SqlSmallInt, length: *mut SqlSmallInt,
            numeric: *mut SqlLen,
        );
    }
}
