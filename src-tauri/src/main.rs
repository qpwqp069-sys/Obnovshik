// Отключает дополнительное окно консоли в релизной сборке Windows.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    obnovshik_lib::run();
}
