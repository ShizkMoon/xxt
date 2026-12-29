//! 签到定位表访问：按 profile 读写与更新。

use std::fmt;

use rusqlite::{OptionalExtension, Row, params};

use super::{Store, StoreError, map_write_error};

#[derive(Clone, PartialEq)]
pub struct CheckinLocation {
    pub profile_id: i64,
    pub latitude: f64,
    pub longitude: f64,
    pub address: String,
    pub updated_at: i64,
}

impl fmt::Debug for CheckinLocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CheckinLocation")
            .field("profile_id", &self.profile_id)
            .field("latitude", &"<redacted>")
            .field("longitude", &"<redacted>")
            .field("address", &"<redacted>")
            .field("updated_at", &self.updated_at)
            .finish()
    }
}

const COLUMNS: &str = "profile_id, latitude, longitude, address, updated_at";

fn location_row(row: &Row<'_>) -> rusqlite::Result<CheckinLocation> {
    Ok(CheckinLocation {
        profile_id: row.get(0)?,
        latitude: row.get(1)?,
        longitude: row.get(2)?,
        address: row.get(3)?,
        updated_at: row.get(4)?,
    })
}

impl Store {
    pub fn checkin_location(&self, profile_id: i64) -> Result<Option<CheckinLocation>, StoreError> {
        Ok(self
            .conn()
            .query_row(
                &format!("SELECT {COLUMNS} FROM checkin_locations WHERE profile_id = ?1"),
                params![profile_id],
                location_row,
            )
            .optional()?)
    }

    pub fn upsert_checkin_location(
        &mut self,
        profile_id: i64,
        latitude: f64,
        longitude: f64,
        address: &str,
        updated_at: i64,
    ) -> Result<CheckinLocation, StoreError> {
        self.conn()
            .execute(
                "INSERT INTO checkin_locations (profile_id, latitude, longitude, address, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(profile_id) DO UPDATE SET
                    latitude = excluded.latitude,
                    longitude = excluded.longitude,
                    address = excluded.address,
                    updated_at = excluded.updated_at",
                params![profile_id, latitude, longitude, address, updated_at],
            )
            .map_err(|err| map_write_error("checkin_location", err))?;
        self.checkin_location(profile_id)?
            .ok_or_else(|| StoreError::NotFound {
                entity: "checkin_location",
                id: profile_id.to_string(),
            })
    }
}
