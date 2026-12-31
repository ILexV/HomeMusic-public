"""Account-scoped preferences and bounded listening summaries."""
import sqlalchemy as sa
from alembic import op

revision = "d72a54138cef"
down_revision = "c3918dbe0a32"
branch_labels = depends_on = None


def upgrade():
    op.create_table(
        "listener_options",
        sa.Column("user_id", sa.Integer(), sa.ForeignKey("users.id", ondelete="CASCADE"), primary_key=True),
        sa.Column("key", sa.String(32), primary_key=True),
        sa.Column("value", sa.JSON(), nullable=False),
        sa.Column("updated_at", sa.DateTime(), nullable=False),
    )


def downgrade():
    op.drop_table("listener_options")
