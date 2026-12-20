# Routes
create_item @ backend/app/api/routes/items.py [api/v1/items] ← frontend/src/components/Items/AddItem.tsx
delete_item @ backend/app/api/routes/items.py [api/v1/items/*] ← frontend/src/components/Items/DeleteItem.tsx
read_item @ backend/app/api/routes/items.py [api/v1/items/*]
read_items @ backend/app/api/routes/items.py [api/v1/items] ← frontend/src/routes/_layout/items.tsx
update_item @ backend/app/api/routes/items.py [api/v1/items/*] ← frontend/src/components/Items/EditItem.tsx
login_access_token @ backend/app/api/routes/login.py [api/v1/login/access-token] ← frontend/src/hooks/useAuth.ts
recover_password @ backend/app/api/routes/login.py [api/v1/password-recovery/*]
recover_password_html_content @ backend/app/api/routes/login.py [api/v1/password-recovery-html-content/*]
reset_password @ backend/app/api/routes/login.py [api/v1/reset-password]
test_token @ backend/app/api/routes/login.py [api/v1/login/test-token]
create_user @ backend/app/api/routes/users.py [api/v1/users] ← frontend/src/components/Admin/AddUser.tsx
delete_user @ backend/app/api/routes/users.py [api/v1/users/*]
delete_user_me @ backend/app/api/routes/users.py [api/v1/users/me]
read_user_by_id @ backend/app/api/routes/users.py [api/v1/users/*]
read_user_me @ backend/app/api/routes/users.py [api/v1/users/me] ← frontend/src/hooks/useAuth.ts
read_users @ backend/app/api/routes/users.py [api/v1/users]
register_user @ backend/app/api/routes/users.py [api/v1/users/signup] ← frontend/src/hooks/useAuth.ts
update_password_me @ backend/app/api/routes/users.py [api/v1/users/me/password]
update_user @ backend/app/api/routes/users.py [api/v1/users/*] ← frontend/src/components/Admin/EditUser.tsx
update_user_me @ backend/app/api/routes/users.py [api/v1/users/me]
