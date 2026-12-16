"""Account-owned release state. Read marks, subscriptions and delivery are independent."""

from datetime import date, datetime

from sqlalchemy import JSON, Date, DateTime, ForeignKey, Index, String
from sqlalchemy.orm import Mapped, mapped_column

from app.models import Base, utcnow


class ReleaseSeen(Base):
    __tablename__ = "release_seen"

    user_id: Mapped[int] = mapped_column(ForeignKey("users.id", ondelete="CASCADE"), primary_key=True)
    ref: Mapped[str] = mapped_column(String(64), primary_key=True)
    seen_at: Mapped[datetime] = mapped_column(DateTime, default=utcnow)


class ArtistSubscription(Base):
    __tablename__ = "artist_subscriptions"

    user_id: Mapped[int] = mapped_column(ForeignKey("users.id", ondelete="CASCADE"), primary_key=True)
    ref: Mapped[str] = mapped_column(String(64), primary_key=True)
    name: Mapped[str] = mapped_column(String(512))
    subscribed_at: Mapped[datetime] = mapped_column(DateTime)
    baseline_refs: Mapped[list[str]] = mapped_column(JSON)
    checked_at: Mapped[datetime | None] = mapped_column(DateTime)


class ReleaseNotification(Base):
    """A delivery belongs to the album, even if multiple subscriptions found it."""
    __tablename__ = "release_notifications"
    __table_args__ = (Index("ix_release_notifications_user_claimed", "user_id", "claimed_at"),)

    user_id: Mapped[int] = mapped_column(ForeignKey("users.id", ondelete="CASCADE"), primary_key=True)
    ref: Mapped[str] = mapped_column(String(64), primary_key=True)
    artist_ref: Mapped[str] = mapped_column(String(64))
    artist: Mapped[str] = mapped_column(String(512))
    title: Mapped[str] = mapped_column(String(1024))
    release_date: Mapped[date] = mapped_column(Date)
    claimed_at: Mapped[datetime] = mapped_column(DateTime)
